//! Background synchronization of the local T3 Code thread index and its
//! compact Dutch status line for [`crate::engine::Snapshot`].
//!
//! Stage 1 (Option A: `t3_thread_list`, `t3_thread_read`, `pull_request_read`,
//! atomic cache save) completes and updates the UI immediately. Stage 2
//! (Option B: `gpt-6-luna` AI cards) runs in a separate single-flight
//! background job that merges cards back only when each thread's `updated_at`
//! still matches the latest on-disk cache.

use crate::engine::MOCK_KEY;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use t3voice_core::secrets::{KEY_OPENAI, SecretStore};
use t3voice_core::{Locale, logln, t, tf};
use t3voice_live::{
    DEFAULT_API_BASE, DEFAULT_SUMMARY_CONCURRENCY, OpenAiSummarizer, SUMMARIZER_PROMPT_VERSION,
    SummaryUrgency, ThreadSummarizer, ThreadSummaryInput,
};
use t3voice_t3::core_api::{
    CoreBaseUrl, CoreClient, CoreClientConfig, CoreCredentialSource, CoreDigestsResult, CoreError,
    CredentialLookup, StoredCoreCredential,
};
use t3voice_t3::{
    Card, DEFAULT_READ_CONCURRENCY, IndexSource, IndexStore, IndexedThread, T3Client, Urgency,
    collect_stale_cards_for_context_pausable, summary_context_key, sync_open_threads,
};
use tokio::sync::{Mutex, Notify};
use tokio::time::Instant;

/// Idle periodic refresh interval (5 minutes).
pub const PERIODIC_REFRESH: Duration = Duration::from_secs(5 * 60);
/// Quiet tick for updating relative age labels and checking periodic refresh.
pub const AGE_TICK: Duration = Duration::from_secs(60);
/// Optional comma-separated list of focus project names or IDs merged with
/// focus projects derived from `memory.md`.
pub const FOCUS_PROJECTS_ENV: &str = "T3VOICE_FOCUS_PROJECTS";

pub fn parse_focus_projects(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn focus_projects_from_env() -> Vec<String> {
    std::env::var(FOCUS_PROJECTS_ENV)
        .ok()
        .map(|raw| parse_focus_projects(&raw))
        .unwrap_or_default()
}

/// Merges focus projects derived from `memory.md` with manual overrides from
/// `T3VOICE_FOCUS_PROJECTS`, deduplicating case-insensitively while preserving order.
pub fn merge_focus_projects(memory_projects: &[String], env_projects: &[String]) -> Vec<String> {
    let mut merged = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in memory_projects.iter().chain(env_projects.iter()) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_lowercase()) {
            merged.push(trimmed.to_owned());
        }
    }
    merged
}

pub fn effective_focus_projects(memory_projects: &[String]) -> Vec<String> {
    merge_focus_projects(memory_projects, &focus_projects_from_env())
}

/// Result of one Option A sync cycle returned to the engine loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncOutcome {
    pub count: Option<usize>,
    pub error: Option<String>,
    /// True when the sync aborted before/during network I/O because a call
    /// became active; caller should keep `pending_refresh = true` until `Idle`.
    pub paused: bool,
}

impl SyncOutcome {
    pub fn paused(count: Option<usize>) -> Self {
        Self {
            count,
            error: None,
            paused: true,
        }
    }
}

/// Engine-side state machine for background index refreshes.
#[derive(Clone, Debug, Default)]
pub struct IndexState {
    pub t3_connected: bool,
    pub syncing: bool,
    pub pending_refresh: bool,
    pub last_count: Option<usize>,
    /// Timestamp of the last successful Option A sync (shown in the age label).
    pub last_synced: Option<Instant>,
    /// Timestamp of the last finished sync attempt (success or failure), used
    /// to schedule automatic five-minute retries after a failed first sync.
    pub last_attempt: Option<Instant>,
    pub last_error: Option<String>,
}

impl IndexState {
    /// Records a refresh request and returns `true` when the caller should
    /// start a sync task immediately (only when T3 is connected, no sync is
    /// running, and no call is active).
    pub fn request_refresh(&mut self, call_active: bool) -> bool {
        if call_active || !self.t3_connected || self.syncing {
            self.pending_refresh = true;
            return false;
        }
        self.syncing = true;
        self.pending_refresh = false;
        true
    }

    /// Marks T3 Code as connected and returns `true` if a deferred sync should
    /// start now.
    pub fn on_t3_connected(&mut self, call_active: bool) -> bool {
        self.t3_connected = true;
        if self.pending_refresh && !self.syncing && !call_active {
            self.syncing = true;
            self.pending_refresh = false;
            true
        } else {
            false
        }
    }

    pub fn on_t3_disconnected(&mut self) {
        self.t3_connected = false;
    }

    /// Starts a previously deferred refresh once the call is idle and T3 Code
    /// is connected.
    pub fn take_pending_refresh(&mut self, call_active: bool) -> bool {
        if self.pending_refresh && self.t3_connected && !self.syncing && !call_active {
            self.syncing = true;
            self.pending_refresh = false;
            true
        } else {
            false
        }
    }

    /// Applies a finished sync outcome and returns `true` if a queued refresh
    /// should run next (caller should still gate on idle call phase).
    pub fn on_finished(&mut self, outcome: SyncOutcome, now: Instant) -> bool {
        self.syncing = false;
        if outcome.paused {
            if let Some(count) = outcome.count {
                self.last_count = Some(count);
            }
            self.pending_refresh = true;
            return self.t3_connected;
        }
        self.last_attempt = Some(now);
        if let Some(count) = outcome.count {
            self.last_count = Some(count);
        }
        if outcome.error.is_none() {
            self.last_synced = Some(now);
            self.last_error = None;
        } else {
            self.last_error = outcome.error;
        }
        self.pending_refresh && self.t3_connected
    }

    /// True when an idle periodic refresh (or automatic retry after failure)
    /// is due.
    pub fn periodic_due(&self, now: Instant, call_active: bool) -> bool {
        !call_active
            && self.t3_connected
            && !self.syncing
            && self
                .last_attempt
                .is_some_and(|at| now.saturating_duration_since(at) >= PERIODIC_REFRESH)
    }

    /// Short status line formatted for `locale`.
    pub fn status_line_for(&self, now: Instant, locale: Locale) -> String {
        if self.syncing {
            return t(locale, "index_status.updating").into();
        }
        if let Some(count) = self.last_count {
            let threads = format_thread_count(locale, count);
            if self.last_error.is_some() {
                return tf(
                    locale,
                    "index_status.refresh_failed",
                    &[("threads", &threads)],
                );
            }
            if let Some(synced) = self.last_synced {
                let age = relative_age(locale, now.saturating_duration_since(synced));
                return tf(
                    locale,
                    "index_status.with_age",
                    &[("threads", &threads), ("age", &age)],
                );
            }
            return tf(locale, "index_status.count_only", &[("threads", &threads)]);
        }
        if let Some(error) = &self.last_error {
            return tf(locale, "index_status.failed", &[("error", error)]);
        }
        String::new()
    }
}

fn format_thread_count(locale: Locale, count: usize) -> String {
    if count == 1 {
        t(locale, "index_status.count_one").into()
    } else {
        let count_s = count.to_string();
        tf(locale, "index_status.count_other", &[("count", &count_s)])
    }
}

fn relative_age(locale: Locale, elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        t(locale, "index_status.age_just_now").into()
    } else if secs < 3600 {
        let count = (secs / 60).to_string();
        tf(locale, "index_status.age_minutes", &[("count", &count)])
    } else {
        let count = (secs / 3600).to_string();
        tf(locale, "index_status.age_hours", &[("count", &count)])
    }
}

fn is_openai_api_base(url: &str) -> bool {
    url.strip_prefix("https://")
        .map(|rest| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .is_some_and(|authority| authority == "api.openai.com")
}

/// Restricts the owner's private `memory.md` to the verified OpenAI Responses
/// endpoint (matching the same trust boundary as the real OpenAI API key) so
/// non-OpenAI or local mock URLs never receive private memory implicitly.
pub fn effective_summarizer_memory(
    api_base: &str,
    real_key_allowed: bool,
    memory: Option<String>,
) -> Option<String> {
    if real_key_allowed && is_openai_api_base(api_base) {
        memory
    } else {
        None
    }
}

/// Computes the trust- and locale-scoped cache invalidation key for cached
/// thread cards. Scopes card reuse to the Responses endpoint, the call's trust
/// mode (`real_key_allowed`), AND the active `locale`, so switching language or
/// endpoint immediately invalidates cards from another context.
pub fn summarizer_context_key(
    api_base: &str,
    real_key_allowed: bool,
    model: &str,
    locale: Locale,
    memory_context: Option<String>,
) -> String {
    if let Some((base, environment)) = core_source(real_key_allowed) {
        return summary_context_key(
            &format!("core|{base}|{environment}"),
            model,
            &format!("digest-v1|{}", locale.code()),
            None,
        );
    }
    let trusted_memory = effective_summarizer_memory(api_base, real_key_allowed, memory_context);
    let scoped_endpoint = if real_key_allowed {
        format!("trusted|{}", api_base.trim())
    } else {
        format!("untrusted|{}", api_base.trim())
    };
    summary_context_key(
        &scoped_endpoint,
        model,
        &format!("{SUMMARIZER_PROMPT_VERSION}|{}", locale.code()),
        trusted_memory.as_deref(),
    )
}

fn core_source(trusted: bool) -> Option<(String, String)> {
    if !trusted || std::env::var("T3VOICE_CORE_SUMMARIES").as_deref() != Ok("1") {
        return None;
    }
    let settings = crate::core_shadow::CoreShadowSettings::from_env();
    Some((
        settings.base_url,
        settings.environment_id.unwrap_or_else(|| "local".into()),
    ))
}

async fn fetch_core_cards(
    source: (String, String),
    secrets: Arc<dyn SecretStore>,
    threads: &[IndexedThread],
    context: &str,
    locale: Locale,
) -> Result<CoreDigestsResult, CoreError> {
    let (base, environment) = source;
    let client = CoreClient::new(CoreClientConfig::new(
        CoreBaseUrl::parse(&base).map_err(|_| CoreError::Setup)?,
    ))?;
    let lookup =
        tokio::task::spawn_blocking(move || StoredCoreCredential::new(secrets).credential())
            .await
            .map_err(|_| CoreError::Setup)?;
    let CredentialLookup::Found(credential) = lookup else {
        return Err(CoreError::Unauthenticated);
    };
    client
        .summary_cards(&credential, &environment, threads, context, locale)
        .await
}

/// Resolves the OpenAI key for background summarization without leaking the
/// real key to non-OpenAI hosts and without calling real OpenAI during mock runs.
async fn summarizer_key(
    api_base: &str,
    real_key_allowed: bool,
    secrets: Arc<dyn SecretStore>,
) -> Option<String> {
    if is_openai_api_base(api_base) {
        if !real_key_allowed {
            return None;
        }
        match tokio::task::spawn_blocking(move || secrets.get(KEY_OPENAI)).await {
            Ok(Ok(Some(key))) if !key.trim().is_empty() => Some(key.trim().to_string()),
            Ok(Ok(_)) => None,
            Ok(Err(error)) => {
                logln!("thread-index: OpenAI-sleutel niet gelezen ({error}); val terug op optie A");
                None
            }
            Err(_) => None,
        }
    } else {
        Some(MOCK_KEY.into())
    }
}

fn summary_input(thread: &IndexedThread) -> ThreadSummaryInput {
    let open_prs = thread
        .pull_requests
        .iter()
        .filter(|pr| pr.is_open())
        .map(|pr| match (&pr.state, &pr.checks) {
            (Some(state), Some(checks)) => format!("#{} ({state}, checks: {checks})", pr.number),
            (Some(state), None) => format!("#{} ({state})", pr.number),
            (None, Some(checks)) => format!("#{} (checks: {checks})", pr.number),
            (None, None) => format!("#{}", pr.number),
        })
        .collect();
    ThreadSummaryInput {
        title: thread.title.clone(),
        project: thread
            .project_name
            .clone()
            .or_else(|| thread.project_id.clone()),
        status: thread.status.clone(),
        latest_run_status: thread.latest_run_status.clone(),
        waiting_for_input: thread.waiting_for_input,
        pending_question: thread.pending_question.clone(),
        open_prs,
        last_message_snippet: thread.last_message_snippet.clone(),
    }
}

fn map_urgency(urgency: SummaryUrgency) -> Urgency {
    match urgency {
        SummaryUrgency::High => Urgency::High,
        SummaryUrgency::Medium => Urgency::Medium,
        SummaryUrgency::Low => Urgency::Low,
    }
}

/// Callback returning the current effective focus project list (memory + env)
/// at the moment an index sync or card-enrichment pass saves to disk.
pub type FocusProjectsResolver = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// Callback returning the current non-expired owner memory text for the
/// background summarizer (and cache-invalidation fingerprint).
pub type MemoryContextResolver = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// Configuration bundled for one background index sync and its optional
/// card-enrichment pass.
#[derive(Clone)]
pub struct SyncConfig {
    pub api_base: String,
    pub summarizer_model: String,
    pub real_key_allowed: bool,
    pub secrets: Arc<dyn SecretStore>,
    pub focus_resolver: FocusProjectsResolver,
    pub memory_resolver: MemoryContextResolver,
    /// How new cards address the owner; not part of the card context.
    pub owner_name: t3voice_core::OwnerName,
    /// Active target locale for summary cards and Core summary language matching.
    pub locale: Locale,
}

async fn wait_for_call_active(call_active: &AtomicBool, call_started: &Notify) {
    loop {
        let notified = call_started.notified();
        if call_active.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

/// Outcome of one Stage 2 background card-enrichment pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnrichmentOutcome {
    applied: usize,
    context_changed: bool,
    paused: bool,
}

/// Coordinates fast Option A syncs and a separate single-flight Option B card
/// enrichment job around a shared cache file lock.
#[derive(Clone, Default)]
pub struct IndexCoordinator {
    core_secrets: Option<Arc<dyn SecretStore>>,
    cache_lock: Arc<Mutex<()>>,
    enrich_running: Arc<AtomicBool>,
    enrich_pending: Arc<AtomicBool>,
    call_active: Arc<AtomicBool>,
    call_started: Arc<Notify>,
    paused_enrichment: Arc<std::sync::Mutex<Option<(IndexStore, SyncConfig)>>>,
}

impl IndexCoordinator {
    /// Creates a coordinator sharing the engine's `call_active` flag and
    /// `call_started` notifier so in-flight Stage 1 pagination/reads and Stage 2
    /// OpenAI summarization pause immediately when a call starts.
    pub fn with_call_signal(call_active: Arc<AtomicBool>, call_started: Arc<Notify>) -> Self {
        Self {
            call_active,
            call_started,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_call_active(call_active: Arc<AtomicBool>) -> Self {
        Self::with_call_signal(call_active, Arc::new(Notify::new()))
    }

    pub fn is_call_active(&self) -> bool {
        self.call_active.load(Ordering::SeqCst)
    }

    /// Resumes any Stage 2 card-enrichment job that was paused or deferred while
    /// a call was active.
    pub fn resume_if_paused(&self) {
        if self.is_call_active() {
            return;
        }
        let pending = self
            .paused_enrichment
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some((store, config)) = pending {
            self.schedule_enrichment(store, config);
        }
    }
    /// Runs Option A synchronization and saves it atomically, then kicks off
    /// background AI card enrichment without waiting for it to finish.
    pub async fn run_sync(&self, t3: Arc<T3Client>, config: SyncConfig) -> SyncOutcome {
        let Some(store) = IndexStore::from_env() else {
            return SyncOutcome {
                count: None,
                error: Some(t(config.locale, "index_status.cache_path_missing").into()),
                paused: false,
            };
        };
        let mut sync = self.clone();
        let use_core = core_source(config.real_key_allowed).is_some();
        if use_core {
            sync.core_secrets = Some(config.secrets.clone());
        }
        let (outcome, needs_cards) = sync
            .run_option_a(
                &store,
                t3,
                &config.api_base,
                config.real_key_allowed,
                &config.summarizer_model,
                config.locale,
                &config.focus_resolver,
                &config.memory_resolver,
            )
            .await;

        if outcome.error.is_none() && needs_cards && !use_core {
            let can_summarize = config.real_key_allowed || config.api_base != DEFAULT_API_BASE;
            if can_summarize {
                self.schedule_enrichment(store, config);
            }
        }

        outcome
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_option_a(
        &self,
        store: &IndexStore,
        source: Arc<dyn IndexSource>,
        api_base: &str,
        real_key_allowed: bool,
        summarizer_model: &str,
        locale: Locale,
        focus_resolver: &FocusProjectsResolver,
        memory_resolver: &MemoryContextResolver,
    ) -> (SyncOutcome, bool) {
        let existing = {
            let _guard = self.cache_lock.lock().await;
            let load_store = store.clone();
            tokio::task::spawn_blocking(move || load_store.load())
                .await
                .unwrap_or_default()
        };
        let cached_count = (!existing.threads.is_empty()).then_some(existing.threads.len());
        if self.is_call_active() {
            return (SyncOutcome::paused(cached_count), false);
        }
        let initial_focus = focus_resolver();
        // Cancel the entire Stage 1 pass (pagination, snippet JoinSet, and PR
        // refresh) immediately if a call starts, without logging bogus read
        // errors or clobbering the healthy on-disk cache.
        let sync_result = tokio::select! {
            biased;
            () = wait_for_call_active(&self.call_active, &self.call_started) => {
                return (SyncOutcome::paused(cached_count), false);
            }
            result = sync_open_threads(&existing, source, &initial_focus, DEFAULT_READ_CONCURRENCY) => result,
        };
        let (mut index, stats) = match sync_result {
            Ok(result) => result,
            Err(error) => {
                logln!("thread-index: sync mislukt: {error}");
                return (
                    SyncOutcome {
                        count: cached_count,
                        error: Some(short_error(&error.to_string())),
                        paused: false,
                    },
                    false,
                );
            }
        };

        let expected_context = summarizer_context_key(
            api_base,
            real_key_allowed,
            summarizer_model,
            locale,
            memory_resolver(),
        );
        let central_cards = if let (Some(source), Some(secrets)) =
            (core_source(real_key_allowed), self.core_secrets.clone())
        {
            let result = tokio::select! {
                biased;
                ()=wait_for_call_active(&self.call_active,&self.call_started)=>return (SyncOutcome::paused(cached_count),false),
                result=fetch_core_cards(source,secrets,&index.threads,&expected_context,locale)=>result,
            };
            match result {
                Ok(digests) => {
                    if digests.language_mismatches > 0 || digests.unspecified_language > 0 {
                        logln!(
                            "core-summaries: locale={} accepted={} language_mismatches={} unspecified_language={}",
                            locale.code(),
                            digests.cards.len(),
                            digests.language_mismatches,
                            digests.unspecified_language
                        );
                    }
                    Some(digests.cards)
                }
                Err(_) => {
                    logln!("core-summaries: niet beschikbaar, lokale threadgegevens gebruikt");
                    Some(std::collections::HashMap::new())
                }
            }
        } else {
            None
        };
        let save_result = {
            let _guard = self.cache_lock.lock().await;
            let current_focus = focus_resolver();
            // Re-load the latest cache under `cache_lock` and merge any still-valid
            // cards saved by Option B while Option A's network requests were in flight.
            let reload_store = store.clone();
            let latest_on_disk = tokio::task::spawn_blocking(move || reload_store.load())
                .await
                .unwrap_or_default();
            let disk_cards: std::collections::HashMap<String, Card> = latest_on_disk
                .threads
                .into_iter()
                .filter_map(|t| t.card.map(|c| (t.thread_id, c)))
                .collect();
            if !disk_cards.is_empty() {
                index.apply_cards_for_context(disk_cards, &current_focus, Some(&expected_context));
            }
            // Drop any card whose summarizer context no longer matches so failed
            // or pending regeneration can never leave stale urgency/actions active.
            index.expire_cards_for_context(Some(&expected_context));
            if let Some(cards) = central_cards {
                for thread in &mut index.threads {
                    thread.card = None;
                }
                let applied =
                    index.apply_cards_for_context(cards, &current_focus, Some(&expected_context));
                logln!("core-summaries: toegepast={applied}");
            }
            // Precompute the full priority order, per-project counts, top five,
            // and advisory close candidates from local data only (no extra
            // model calls) so a fresh silent briefing can answer standard
            // priority questions directly.
            index.refresh_priorities(&current_focus, Some(&expected_context));
            let save_store = store.clone();
            let snapshot_a = index.clone();
            tokio::task::spawn_blocking(move || save_store.save(&snapshot_a))
                .await
                .unwrap_or_else(|_| {
                    Err(t3voice_core::Error::Other(
                        t(locale, "index_status.save_aborted").into(),
                    ))
                })
        };
        if let Err(error) = save_result {
            logln!("thread-index: optie-A cache opslaan mislukt: {error}");
            return (
                SyncOutcome {
                    count: cached_count,
                    error: Some(short_error(&error.to_string())),
                    paused: false,
                },
                false,
            );
        }

        let needs_cards = index
            .threads
            .iter()
            .any(|t| t.has_fresh_read() && !t.has_fresh_card_for_context(Some(&expected_context)));
        logln!(
            "thread-index: total={} added={} updated={} unchanged={} removed={} read_errors={} pr_checks={} summarizer={} needs_cards={needs_cards}",
            stats.total,
            stats.added,
            stats.updated,
            stats.unchanged,
            stats.removed,
            stats.read_errors,
            stats.pr_checks_refreshed,
            summarizer_model,
        );

        (
            SyncOutcome {
                count: Some(index.threads.len()),
                error: None,
                paused: false,
            },
            needs_cards,
        )
    }

    fn schedule_enrichment(&self, store: IndexStore, config: SyncConfig) {
        if self.is_call_active() {
            *self
                .paused_enrichment
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some((store, config));
            self.enrich_pending.store(true, Ordering::SeqCst);
            if !self.is_call_active() {
                self.resume_if_paused();
            }
            return;
        }
        self.enrich_pending.store(true, Ordering::SeqCst);
        if self
            .enrich_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let coordinator = self.clone();
        tokio::spawn(async move {
            let mut paused = false;
            while coordinator.enrich_pending.swap(false, Ordering::SeqCst) {
                if coordinator.is_call_active() {
                    paused = true;
                    break;
                }
                let Some(key) = summarizer_key(
                    &config.api_base,
                    config.real_key_allowed,
                    config.secrets.clone(),
                )
                .await
                else {
                    break;
                };
                if coordinator.is_call_active() {
                    paused = true;
                    break;
                }
                let raw_memory = (config.memory_resolver)();
                let pass_memory = effective_summarizer_memory(
                    &config.api_base,
                    config.real_key_allowed,
                    raw_memory.clone(),
                );
                let pass_context = summarizer_context_key(
                    &config.api_base,
                    config.real_key_allowed,
                    &config.summarizer_model,
                    config.locale,
                    raw_memory,
                );
                let summarizer: Arc<dyn ThreadSummarizer> = Arc::new(
                    OpenAiSummarizer::new(key, config.api_base.clone())
                        .with_model(config.summarizer_model.clone())
                        .with_locale(config.locale)
                        .with_memory_context(pass_memory)
                        .with_owner_name(config.owner_name.clone())
                        .with_pause_signal(
                            coordinator.call_active.clone(),
                            coordinator.call_started.clone(),
                        ),
                );
                let outcome = coordinator
                    .run_enrichment_pass(
                        &store,
                        summarizer,
                        &config.api_base,
                        config.real_key_allowed,
                        &config.summarizer_model,
                        config.locale,
                        &pass_context,
                        &config.focus_resolver,
                        &config.memory_resolver,
                    )
                    .await;
                if outcome.context_changed {
                    coordinator.enrich_pending.store(true, Ordering::SeqCst);
                }
                if outcome.paused {
                    paused = true;
                    break;
                }
            }
            if paused {
                coordinator
                    .paused_enrichment
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert((store.clone(), config.clone()));
                coordinator.enrich_pending.store(true, Ordering::SeqCst);
            }
            coordinator.enrich_running.store(false, Ordering::SeqCst);
            // Guard against a request or call-end arriving right before clearing `enrich_running`.
            if coordinator.enrich_pending.load(Ordering::SeqCst) {
                if coordinator.is_call_active() {
                    coordinator
                        .paused_enrichment
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_or_insert((store, config));
                    if !coordinator.is_call_active() {
                        coordinator.resume_if_paused();
                    }
                } else {
                    let (next_store, next_config) = coordinator
                        .paused_enrichment
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                        .unwrap_or((store, config));
                    coordinator.schedule_enrichment(next_store, next_config);
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_enrichment_pass(
        &self,
        store: &IndexStore,
        summarizer: Arc<dyn ThreadSummarizer>,
        api_base: &str,
        real_key_allowed: bool,
        summarizer_model: &str,
        locale: Locale,
        pass_context: &str,
        focus_resolver: &FocusProjectsResolver,
        memory_resolver: &MemoryContextResolver,
    ) -> EnrichmentOutcome {
        let candidates = {
            let _guard = self.cache_lock.lock().await;
            let load_store = store.clone();
            tokio::task::spawn_blocking(move || load_store.load())
                .await
                .unwrap_or_default()
                .threads
        };

        let call_active = self.call_active.clone();
        let (cards, stats, paused) = collect_stale_cards_for_context_pausable(
            &candidates,
            Some(pass_context),
            DEFAULT_SUMMARY_CONCURRENCY,
            Some(call_active.clone()),
            move |thread| {
                let summarizer = summarizer.clone();
                let call_active = call_active.clone();
                async move {
                    let input = summary_input(&thread);
                    if call_active.load(Ordering::SeqCst) {
                        return Ok(None);
                    }
                    let Some(summary) = summarizer.summarize_if_idle(&input).await? else {
                        return Ok(None);
                    };
                    Ok(Some(Card {
                        goal: summary.goal,
                        state: summary.state,
                        action_for_owner: summary.action_for_owner,
                        waiting_for_answer: summary.waiting_for_answer,
                        ready_for_review_or_settle: summary.ready_for_review_or_settle,
                        urgency: map_urgency(summary.urgency),
                        reason: summary.reason,
                        summarized_updated_at: thread.updated_at,
                        summarized_fingerprint: None,
                        summarized_context: None,
                        language: Some(locale.code().to_owned()),
                    }))
                }
            },
        )
        .await;

        if stats.attempted == 0 {
            if paused {
                logln!(
                    "thread-index: model={summarizer_model} samenvatten gepauzeerd tijdens gesprek"
                );
            }
            return EnrichmentOutcome {
                applied: 0,
                context_changed: false,
                paused,
            };
        }

        if cards.is_empty() {
            logln!(
                "thread-index: model={summarizer_model} cards_attempted={} cards_ok={} cards_failed={} cards_applied=0 paused={paused}",
                stats.attempted,
                stats.succeeded,
                stats.failed,
            );
            return EnrichmentOutcome {
                applied: 0,
                context_changed: false,
                paused,
            };
        }

        // Re-load the latest cache under `cache_lock`, resolve the latest focus
        // projects and memory context right before saving, and apply only cards
        // whose revision and summarizer context still match.
        let (applied, context_changed) = {
            let _guard = self.cache_lock.lock().await;
            let current_context = summarizer_context_key(
                api_base,
                real_key_allowed,
                summarizer_model,
                locale,
                memory_resolver(),
            );
            if current_context != pass_context {
                (0, true)
            } else {
                let current_focus = focus_resolver();
                let load_store = store.clone();
                let mut latest = tokio::task::spawn_blocking(move || load_store.load())
                    .await
                    .unwrap_or_default();
                let applied =
                    latest.apply_cards_for_context(cards, &current_focus, Some(pass_context));
                if applied > 0 {
                    latest.refresh_priorities(&current_focus, Some(pass_context));
                    let save_store = store.clone();
                    if let Err(error) =
                        tokio::task::spawn_blocking(move || save_store.save(&latest))
                            .await
                            .unwrap_or_else(|_| {
                                Err(t3voice_core::Error::Other(
                                    t(locale, "index_status.save_aborted").into(),
                                ))
                            })
                    {
                        logln!("thread-index: kaart-cache opslaan mislukt: {error}");
                    }
                }
                (applied, false)
            }
        };

        logln!(
            "thread-index: model={summarizer_model} cards_attempted={} cards_ok={} cards_failed={} cards_applied={applied} context_changed={context_changed} paused={paused}",
            stats.attempted,
            stats.succeeded,
            stats.failed,
        );
        EnrichmentOutcome {
            applied,
            context_changed,
            paused,
        }
    }
}

fn short_error(text: &str) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= 48 {
        clean
    } else {
        clean.chars().take(47).chain(['…']).collect()
    }
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires a trusted local T3, a Core grant and a separate empty test index"]
async fn live_core_briefing() {
    use t3voice_core::secrets::Keychain;
    let settings = crate::engine::Settings::from_env();
    assert!(settings.sends_real_key() && core_source(true).is_some());
    let path = std::env::var("T3VOICE_THREAD_INDEX_PATH").unwrap();
    assert!(path.ends_with("/core-briefing-test.json") && !std::path::Path::new(&path).exists());
    let secrets = Arc::new(Keychain::new());
    let t3 = crate::engine::t3_client(&settings, secrets.clone());
    let ctx = summarizer_context_key(
        &settings.api_base,
        true,
        &settings.summarizer_model,
        settings.locale,
        None,
    );
    let out = IndexCoordinator::default()
        .run_sync(
            t3,
            SyncConfig {
                api_base: settings.api_base,
                real_key_allowed: true,
                summarizer_model: settings.summarizer_model,
                secrets,
                focus_resolver: Arc::new(Vec::new),
                memory_resolver: Arc::new(|| None),
                owner_name: settings.owner_name,
                locale: settings.locale,
            },
        )
        .await;
    assert!(out.error.is_none());
    let mut index = IndexStore::from_env().unwrap().load();
    index.expire_cards_for_context(Some(&ctx));
    let count = index
        .threads
        .iter()
        .filter(|t| t.has_fresh_card() && t.effective_summary().is_some())
        .count();
    println!("local threads={} Core cards={count}", index.threads.len());
    assert!(count > 0);
    assert!(
        !index
            .format_live_briefing_for_context_at(
                &[],
                None,
                Some(&ctx),
                1800,
                index.synced_at_epoch_secs.unwrap()
            )
            .is_empty()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;
    use t3voice_core::{ProjectRef, Result};
    use t3voice_live::ThreadSummary;
    use t3voice_t3::{ListedThread, PullRequestStatus, ThreadIndex, ThreadSnippet};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "t3voice-sync-test-{}-{}-{label}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn status_line_formats_syncing_counts_ages_and_errors() {
        let now = Instant::now();
        let mut state = IndexState::default();
        assert_eq!(state.status_line_for(now, Locale::Nl), "");
        assert_eq!(state.status_line_for(now, Locale::En), "");

        assert!(!state.request_refresh(false));
        assert!(state.pending_refresh);

        assert!(state.on_t3_connected(false));
        assert_eq!(state.status_line_for(now, Locale::Nl), "Index bijwerken…");
        assert_eq!(state.status_line_for(now, Locale::En), "Updating index…");

        assert!(!state.request_refresh(false));
        assert!(state.pending_refresh);

        let queued = state.on_finished(
            SyncOutcome {
                count: Some(26),
                error: None,
                paused: false,
            },
            now,
        );
        assert!(queued);
        assert_eq!(
            state.status_line_for(now, Locale::Nl),
            "Index: 26 threads · zojuist bijgewerkt"
        );
        assert_eq!(
            state.status_line_for(now, Locale::En),
            "Index: 26 threads · just updated"
        );
        assert_eq!(
            state.status_line_for(now + Duration::from_secs(125), Locale::Nl),
            "Index: 26 threads · 2 min geleden"
        );
        assert_eq!(
            state.status_line_for(now + Duration::from_secs(7200), Locale::Nl),
            "Index: 26 threads · 2 uur geleden"
        );

        state.pending_refresh = false;
        state.on_finished(
            SyncOutcome {
                count: Some(1),
                error: None,
                paused: false,
            },
            now,
        );
        assert_eq!(
            state.status_line_for(now, Locale::Nl),
            "Index: 1 thread · zojuist bijgewerkt"
        );

        state.on_finished(
            SyncOutcome {
                count: None,
                error: Some("netwerkfout".into()),
                paused: false,
            },
            now,
        );
        assert_eq!(
            state.status_line_for(now, Locale::Nl),
            "Index: 1 thread · verversen mislukt"
        );
        assert_eq!(
            state.status_line_for(now, Locale::En),
            "Index: 1 thread · refresh failed"
        );
    }

    #[test]
    fn periodic_refresh_retries_after_failed_first_sync() {
        let start = Instant::now();
        let mut state = IndexState {
            t3_connected: true,
            syncing: true,
            ..IndexState::default()
        };
        // Initial sync fails: `last_synced` remains None, `last_attempt` is recorded.
        state.on_finished(
            SyncOutcome {
                count: None,
                error: Some("timeout".into()),
                paused: false,
            },
            start,
        );
        assert!(state.last_synced.is_none());
        assert!(!state.periodic_due(start + Duration::from_secs(299), false));
        assert!(state.periodic_due(start + PERIODIC_REFRESH, false));
        assert!(!state.periodic_due(start + PERIODIC_REFRESH, true));

        state.syncing = true;
        assert!(!state.periodic_due(start + PERIODIC_REFRESH, false));

        state.syncing = false;
        state.on_t3_disconnected();
        assert!(!state.periodic_due(start + PERIODIC_REFRESH, false));
    }

    struct EmptySource;

    #[async_trait::async_trait]
    impl IndexSource for EmptySource {
        async fn projects(&self) -> Result<Vec<ProjectRef>> {
            Ok(Vec::new())
        }
        async fn open_threads(&self) -> Result<Vec<ListedThread>> {
            Ok(Vec::new())
        }
        async fn read_thread_snippet(&self, _: &str, _: usize) -> Result<ThreadSnippet> {
            Ok(ThreadSnippet::default())
        }
        async fn read_pr_status(
            &self,
            _: Option<&str>,
            _: &str,
            _: u64,
        ) -> Result<PullRequestStatus> {
            Ok(PullRequestStatus::default())
        }
    }

    #[tokio::test]
    async fn option_a_save_failure_is_reported_as_an_error() {
        let dir = temp_dir("unwritable");
        std::fs::create_dir_all(&dir).unwrap();
        // A regular file where a parent directory is required guarantees `save` fails.
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let store = IndexStore::new(blocker.join("thread-index.json"));

        let coordinator = IndexCoordinator::default();
        let no_focus: FocusProjectsResolver = Arc::new(Vec::new);
        let no_memory: MemoryContextResolver = Arc::new(|| None);
        let (outcome, needs_cards) = coordinator
            .run_option_a(
                &store,
                Arc::new(EmptySource),
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &no_focus,
                &no_memory,
            )
            .await;
        assert!(outcome.error.is_some());
        assert!(!needs_cards);

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct SlowSummarizer {
        store: IndexStore,
    }

    #[async_trait::async_trait]
    impl ThreadSummarizer for SlowSummarizer {
        async fn summarize(&self, _: &ThreadSummaryInput) -> Result<ThreadSummary> {
            // Simulate a newer Option A refresh updating `t1` while the LLM call is in flight.
            let mut newer = self.store.load();
            newer.threads[0].updated_at = "2026-12-17T13:00:00Z".into();
            newer.threads[0].last_message_snippet = Some("Nieuwere tekst".into());
            self.store.save(&newer).unwrap();

            Ok(ThreadSummary {
                goal: "Oud doel".into(),
                state: "Oude staat".into(),
                action_for_owner: None,
                waiting_for_answer: false,
                ready_for_review_or_settle: false,
                urgency: SummaryUrgency::Low,
                reason: "Oud".into(),
            })
        }
    }

    #[tokio::test]
    async fn enrichment_discards_stale_cards_if_cache_moved_ahead() {
        let dir = temp_dir("stale-card");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let mut initial = ThreadIndex::default();
        initial.threads.push(IndexedThread {
            pinned: None,
            thread_id: "t1".into(),
            project_id: None,
            project_name: None,
            title: "T".into(),
            status: "running".into(),
            updated_at: "2026-12-17T12:00:00Z".into(),
            last_read_updated_at: Some("2026-12-17T12:00:00Z".into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: Some("Oude tekst".into()),
            card: None,
        });
        store.save(&initial).unwrap();

        let coordinator = IndexCoordinator::default();
        let no_focus: FocusProjectsResolver = Arc::new(Vec::new);
        let no_memory: MemoryContextResolver = Arc::new(|| None);
        let pass_ctx = summarizer_context_key(
            DEFAULT_API_BASE,
            true,
            t3voice_live::DEFAULT_SUMMARIZER_MODEL,
            Locale::Nl,
            None,
        );
        let outcome = coordinator
            .run_enrichment_pass(
                &store,
                Arc::new(SlowSummarizer {
                    store: store.clone(),
                }),
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &pass_ctx,
                &no_focus,
                &no_memory,
            )
            .await;
        assert_eq!(outcome.applied, 0);
        assert!(!outcome.context_changed);
        assert!(!outcome.paused);

        let final_index = store.load();
        assert_eq!(final_index.threads[0].updated_at, "2026-12-17T13:00:00Z");
        assert!(final_index.threads[0].card.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct ConcurrentCardWriterSource {
        store: IndexStore,
        thread: ListedThread,
    }

    #[async_trait::async_trait]
    impl IndexSource for ConcurrentCardWriterSource {
        async fn projects(&self) -> Result<Vec<ProjectRef>> {
            Ok(Vec::new())
        }
        async fn open_threads(&self) -> Result<Vec<ListedThread>> {
            // Simulate Option B finishing and saving a fresh card while Option A is in flight.
            let mut on_disk = self.store.load();
            let fp = on_disk.threads[0].summary_fingerprint();
            let ctx = summarizer_context_key(
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                None,
            );
            on_disk.threads[0].card = Some(Card {
                goal: "Vers kaartje".into(),
                state: "Opgeslagen tijdens Option A".into(),
                action_for_owner: None,
                waiting_for_answer: false,
                ready_for_review_or_settle: false,
                urgency: Urgency::Low,
                reason: "Ok".into(),
                summarized_updated_at: on_disk.threads[0].updated_at.clone(),
                summarized_fingerprint: Some(fp),
                summarized_context: Some(ctx),
                language: None,
            });
            self.store.save(&on_disk).unwrap();
            Ok(vec![self.thread.clone()])
        }
        async fn read_thread_snippet(&self, _: &str, _: usize) -> Result<ThreadSnippet> {
            Ok(ThreadSnippet::default())
        }
        async fn read_pr_status(
            &self,
            _: Option<&str>,
            _: &str,
            _: u64,
        ) -> Result<PullRequestStatus> {
            Ok(PullRequestStatus::default())
        }
    }

    #[tokio::test]
    async fn option_a_preserves_valid_cards_saved_concurrently_by_option_b() {
        let dir = temp_dir("concurrent-merge");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let mut initial = ThreadIndex::default();
        initial.threads.push(IndexedThread {
            pinned: None,
            thread_id: "t1".into(),
            project_id: None,
            project_name: None,
            title: "T".into(),
            status: "running".into(),
            updated_at: "2026-12-17T12:00:00Z".into(),
            last_read_updated_at: Some("2026-12-17T12:00:00Z".into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: Some("Bestaande tekst".into()),
            card: None,
        });
        store.save(&initial).unwrap();

        let source = Arc::new(ConcurrentCardWriterSource {
            store: store.clone(),
            thread: ListedThread {
                pinned: None,
                thread_id: "t1".into(),
                project_id: None,
                title: "T".into(),
                status: "running".into(),
                updated_at: "2026-12-17T12:00:00Z".into(),
                waiting_for_input: false,
                pull_requests: Some(Vec::new()),
            },
        });

        let coordinator = IndexCoordinator::default();
        let no_focus: FocusProjectsResolver = Arc::new(Vec::new);
        let no_memory: MemoryContextResolver = Arc::new(|| None);
        let (outcome, needs_cards) = coordinator
            .run_option_a(
                &store,
                source,
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &no_focus,
                &no_memory,
            )
            .await;
        assert!(outcome.error.is_none());
        assert!(!needs_cards);

        let saved = store.load();
        assert_eq!(
            saved.threads[0].effective_summary(),
            Some("Opgeslagen tijdens Option A")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn focus_projects_env_list_is_trimmed_and_ignores_blanks() {
        assert_eq!(
            parse_focus_projects(" T3 Voice , , proj-123 , Sparrow "),
            vec!["T3 Voice", "proj-123", "Sparrow"]
        );
        assert!(parse_focus_projects(" , ").is_empty());
    }

    #[test]
    fn merge_focus_projects_deduplicates_case_insensitively_and_keeps_env_overrides() {
        let memory = vec!["QRT".into(), "Sparrow".into(), "tidewater".into()];
        let env = vec![
            "tidewater".into(),
            "  proj-custom  ".into(),
            " ".into(),
            "SPARROW".into(),
        ];
        assert_eq!(
            merge_focus_projects(&memory, &env),
            vec!["QRT", "Sparrow", "tidewater", "proj-custom"]
        );
    }

    struct FocusFlippingSummarizer {
        focus: Arc<std::sync::RwLock<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl ThreadSummarizer for FocusFlippingSummarizer {
        async fn summarize(&self, _: &ThreadSummaryInput) -> Result<ThreadSummary> {
            // Simulate Notion sync changing focus projects while card generation is in flight.
            *self.focus.write().unwrap() = vec!["tidewater".into()];
            Ok(ThreadSummary {
                goal: "Doel".into(),
                state: "Loopt".into(),
                action_for_owner: None,
                waiting_for_answer: false,
                ready_for_review_or_settle: false,
                urgency: SummaryUrgency::Low,
                reason: "Actief".into(),
            })
        }
    }

    #[tokio::test]
    async fn enrichment_sorts_with_latest_focus_projects_when_saving() {
        let dir = temp_dir("enrichment-focus-refresh");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let mut initial = ThreadIndex::default();
        initial.threads.push(IndexedThread {
            pinned: None,
            thread_id: "t-other".into(),
            project_id: None,
            project_name: Some("saffron".into()),
            title: "saffron taak".into(),
            status: "running".into(),
            updated_at: "2026-12-17T14:00:00Z".into(),
            last_read_updated_at: Some("2026-12-17T14:00:00Z".into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: Some("Bezig".into()),
            card: None,
        });
        initial.threads.push(IndexedThread {
            pinned: None,
            thread_id: "t-tidewater".into(),
            project_id: None,
            project_name: Some("tidewater".into()),
            title: "tidewater taak".into(),
            status: "running".into(),
            updated_at: "2026-12-17T12:00:00Z".into(),
            last_read_updated_at: Some("2026-12-17T12:00:00Z".into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: Some("Bezig".into()),
            card: None,
        });
        store.save(&initial).unwrap();

        let shared_focus = Arc::new(std::sync::RwLock::new(vec!["saffron".to_owned()]));
        let resolver: FocusProjectsResolver = {
            let shared_focus = shared_focus.clone();
            Arc::new(move || shared_focus.read().unwrap().clone())
        };
        let coordinator = IndexCoordinator::default();
        let no_memory: MemoryContextResolver = Arc::new(|| None);
        let pass_ctx = summarizer_context_key(
            DEFAULT_API_BASE,
            true,
            t3voice_live::DEFAULT_SUMMARIZER_MODEL,
            Locale::Nl,
            None,
        );
        let outcome = coordinator
            .run_enrichment_pass(
                &store,
                Arc::new(FocusFlippingSummarizer {
                    focus: shared_focus.clone(),
                }),
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &pass_ctx,
                &resolver,
                &no_memory,
            )
            .await;
        assert_eq!(outcome.applied, 2);
        assert!(!outcome.context_changed);
        assert!(!outcome.paused);

        let saved = store.load();
        assert_eq!(saved.threads[0].thread_id, "t-tidewater");
        assert_eq!(saved.threads[1].thread_id, "t-other");

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct FocusFlippingOptionASource {
        focus: Arc<std::sync::RwLock<Vec<String>>>,
        threads: Vec<ListedThread>,
    }

    #[async_trait::async_trait]
    impl IndexSource for FocusFlippingOptionASource {
        async fn projects(&self) -> Result<Vec<ProjectRef>> {
            Ok(vec![
                ProjectRef {
                    id: "p-saffron".into(),
                    name: "saffron".into(),
                    path: None,
                    updated_at: None,
                },
                ProjectRef {
                    id: "p-tidewater".into(),
                    name: "tidewater".into(),
                    path: None,
                    updated_at: None,
                },
            ])
        }
        async fn open_threads(&self) -> Result<Vec<ListedThread>> {
            // Simulate focus changing while Option A network calls are in flight.
            *self.focus.write().unwrap() = vec!["tidewater".into()];
            Ok(self.threads.clone())
        }
        async fn read_thread_snippet(&self, _: &str, _: usize) -> Result<ThreadSnippet> {
            Ok(ThreadSnippet::default())
        }
        async fn read_pr_status(
            &self,
            _: Option<&str>,
            _: &str,
            _: u64,
        ) -> Result<PullRequestStatus> {
            Ok(PullRequestStatus::default())
        }
    }

    #[tokio::test]
    async fn option_a_resorts_when_focus_changes_and_stale_disk_cards_do_not_apply() {
        let dir = temp_dir("option-a-focus-stale-cards");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let mut initial = ThreadIndex::default();
        initial.threads.push(IndexedThread {
            pinned: None,
            thread_id: "t-saffron".into(),
            project_id: Some("p-saffron".into()),
            project_name: Some("saffron".into()),
            title: "saffron".into(),
            status: "running".into(),
            updated_at: "2026-12-17T10:00:00Z".into(),
            last_read_updated_at: Some("2026-12-17T10:00:00Z".into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: Some("Oud".into()),
            card: Some(Card {
                goal: "Oud".into(),
                state: "Oud".into(),
                action_for_owner: None,
                waiting_for_answer: false,
                ready_for_review_or_settle: false,
                urgency: Urgency::Low,
                reason: "Oud".into(),
                summarized_updated_at: "2026-12-17T10:00:00Z".into(),
                summarized_fingerprint: Some("stale-fp".into()),
                summarized_context: None,
                language: None,
            }),
        });
        store.save(&initial).unwrap();

        let shared_focus = Arc::new(std::sync::RwLock::new(vec!["saffron".to_owned()]));
        let resolver: FocusProjectsResolver = {
            let shared_focus = shared_focus.clone();
            Arc::new(move || shared_focus.read().unwrap().clone())
        };
        let source = Arc::new(FocusFlippingOptionASource {
            focus: shared_focus.clone(),
            threads: vec![
                ListedThread {
                    pinned: None,
                    thread_id: "t-saffron".into(),
                    project_id: Some("p-saffron".into()),
                    title: "saffron".into(),
                    status: "running".into(),
                    updated_at: "2026-12-17T14:00:00Z".into(),
                    waiting_for_input: false,
                    pull_requests: Some(Vec::new()),
                },
                ListedThread {
                    pinned: None,
                    thread_id: "t-tidewater".into(),
                    project_id: Some("p-tidewater".into()),
                    title: "tidewater".into(),
                    status: "running".into(),
                    updated_at: "2026-12-17T12:00:00Z".into(),
                    waiting_for_input: false,
                    pull_requests: Some(Vec::new()),
                },
            ],
        });

        let coordinator = IndexCoordinator::default();
        let no_memory: MemoryContextResolver = Arc::new(|| None);
        let (outcome, _) = coordinator
            .run_option_a(
                &store,
                source,
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &resolver,
                &no_memory,
            )
            .await;
        assert!(outcome.error.is_none());

        let saved = store.load();
        assert_eq!(saved.threads[0].thread_id, "t-tidewater");
        assert_eq!(saved.threads[1].thread_id, "t-saffron");

        // The refresh precomputes and persists the priority digest with the
        // focus and summarizer context in effect at save time.
        let expected_context = summarizer_context_key(
            DEFAULT_API_BASE,
            true,
            t3voice_live::DEFAULT_SUMMARIZER_MODEL,
            Locale::Nl,
            None,
        );
        let tidewater_focus = vec!["tidewater".to_owned()];
        let digest = saved
            .valid_priorities(&tidewater_focus, Some(&expected_context))
            .expect("refresh stores a digest valid for the current focus and context");
        assert_eq!(digest.per_project.iter().map(|p| p.count).sum::<usize>(), 2);
        // No cards yet: the digest must say so, so the briefing falls back.
        assert!(!digest.complete);
        assert!(digest.close_candidates.is_empty());
        assert!(
            saved
                .valid_priorities(&["saffron".to_owned()], Some(&expected_context))
                .is_none(),
            "a focus change after refresh invalidates the digest"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct StaticSource(Vec<ListedThread>);

    #[async_trait::async_trait]
    impl IndexSource for StaticSource {
        async fn projects(&self) -> Result<Vec<ProjectRef>> {
            Ok(Vec::new())
        }
        async fn open_threads(&self) -> Result<Vec<ListedThread>> {
            Ok(self.0.clone())
        }
        async fn read_thread_snippet(&self, _: &str, _: usize) -> Result<ThreadSnippet> {
            Ok(ThreadSnippet {
                last_message_snippet: Some("Bestaande tekst".into()),
                ..ThreadSnippet::default()
            })
        }
        async fn read_pr_status(
            &self,
            _: Option<&str>,
            _: &str,
            _: u64,
        ) -> Result<PullRequestStatus> {
            Ok(PullRequestStatus::default())
        }
    }

    struct MemoryFlippingSummarizer {
        memory: Arc<std::sync::RwLock<Option<String>>>,
        next_memory: Option<String>,
    }

    #[async_trait::async_trait]
    impl ThreadSummarizer for MemoryFlippingSummarizer {
        async fn summarize(&self, _: &ThreadSummaryInput) -> Result<ThreadSummary> {
            if let Some(next) = &self.next_memory {
                *self.memory.write().unwrap() = Some(next.clone());
            }
            Ok(ThreadSummary {
                goal: "Vernieuwd doel".into(),
                state: "Vernieuwde staat".into(),
                action_for_owner: Some("Check kaartje".into()),
                waiting_for_answer: false,
                ready_for_review_or_settle: true,
                urgency: SummaryUrgency::Medium,
                reason: "Context bijgewerkt".into(),
            })
        }
    }

    #[tokio::test]
    async fn model_or_memory_change_triggers_card_invalidation_and_regeneration() {
        let dir = temp_dir("context-invalidation");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let memory = Arc::new(std::sync::RwLock::new(Some(
            "Focus: Q4 tidewater-pilot".to_owned(),
        )));
        let memory_resolver: MemoryContextResolver = {
            let memory = memory.clone();
            Arc::new(move || memory.read().unwrap().clone())
        };
        let no_focus: FocusProjectsResolver = Arc::new(Vec::new);

        let initial_ctx = summarizer_context_key(
            DEFAULT_API_BASE,
            true,
            "gpt-6-luna",
            Locale::Nl,
            Some("Focus: Q4 tidewater-pilot".into()),
        );
        let mut initial = ThreadIndex::default();
        let mut thread = IndexedThread {
            pinned: None,
            thread_id: "t1".into(),
            project_id: None,
            project_name: Some("tidewater".into()),
            title: "Pilot".into(),
            status: "completed".into(),
            updated_at: "2026-12-17T12:00:00Z".into(),
            last_read_updated_at: Some("2026-12-17T12:00:00Z".into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: Some("Bestaande tekst".into()),
            card: None,
        };
        let fp = thread.summary_fingerprint();
        thread.card = Some(Card {
            goal: "Oud".into(),
            state: "Oud".into(),
            action_for_owner: None,
            waiting_for_answer: false,
            ready_for_review_or_settle: false,
            urgency: Urgency::Low,
            reason: "Oud".into(),
            summarized_updated_at: thread.updated_at.clone(),
            summarized_fingerprint: Some(fp),
            summarized_context: Some(initial_ctx.clone()),
            language: None,
        });
        initial.threads.push(thread);
        store.save(&initial).unwrap();

        let source = Arc::new(StaticSource(vec![ListedThread {
            pinned: None,
            thread_id: "t1".into(),
            project_id: None,
            title: "Pilot".into(),
            status: "completed".into(),
            updated_at: "2026-12-17T12:00:00Z".into(),
            waiting_for_input: false,
            pull_requests: Some(Vec::new()),
        }]));

        let coordinator = IndexCoordinator::default();

        // Private memory is strictly restricted to verified `https://api.openai.com`.
        assert_eq!(
            effective_summarizer_memory(
                "https://api.openai.com",
                true,
                Some("Privé geheugen".into()),
            ),
            Some("Privé geheugen".into())
        );
        for (url, allowed) in [
            ("http://127.0.0.1:9000", true),
            ("https://evil.test", true),
            ("https://api.openai.com.evil.test", true),
            ("https://api.openai.com", false),
        ] {
            assert_eq!(
                effective_summarizer_memory(url, allowed, Some("Privé geheugen".into())),
                None,
                "real memory must not be sent to {url} (allowed={allowed})"
            );
        }

        // 1. Same model + same memory -> card is fresh (`needs_cards == false`).
        let (outcome, needs_cards) = coordinator
            .run_option_a(
                &store,
                source.clone(),
                DEFAULT_API_BASE,
                true,
                "gpt-6-luna",
                Locale::Nl,
                &no_focus,
                &memory_resolver,
            )
            .await;
        assert!(outcome.error.is_none());
        assert!(!needs_cards);

        // 2. Switching model to `gpt-6.1-terra` immediately expires the old card on
        //    disk (so failed regeneration never keeps stale urgency/actions active)
        //    and sets `needs_cards == true`.
        let (outcome, needs_cards) = coordinator
            .run_option_a(
                &store,
                source.clone(),
                DEFAULT_API_BASE,
                true,
                "gpt-6.1-terra",
                Locale::Nl,
                &no_focus,
                &memory_resolver,
            )
            .await;
        assert!(outcome.error.is_none());
        assert!(needs_cards);
        assert!(
            store.load().threads[0].card.is_none(),
            "stale-context card must be cleared immediately during Option A"
        );

        // 3. If memory changes mid-flight during summarization, stale-context cards are discarded
        //    and `context_changed == true` asks the scheduler for an immediate fresh pass.
        let terra_old_ctx = summarizer_context_key(
            DEFAULT_API_BASE,
            true,
            "gpt-6.1-terra",
            Locale::Nl,
            Some("Focus: Q4 tidewater-pilot".into()),
        );
        let outcome = coordinator
            .run_enrichment_pass(
                &store,
                Arc::new(MemoryFlippingSummarizer {
                    memory: memory.clone(),
                    next_memory: Some("Focus: Q4 QRT retour".into()),
                }),
                DEFAULT_API_BASE,
                true,
                "gpt-6.1-terra",
                Locale::Nl,
                &terra_old_ctx,
                &no_focus,
                &memory_resolver,
            )
            .await;
        assert_eq!(outcome.applied, 0);
        assert!(outcome.context_changed);
        assert!(!outcome.paused);

        // 4. Fresh pass with updated memory applies and stamps the new context key.
        let terra_new_ctx = summarizer_context_key(
            DEFAULT_API_BASE,
            true,
            "gpt-6.1-terra",
            Locale::Nl,
            Some("Focus: Q4 QRT retour".into()),
        );
        let outcome = coordinator
            .run_enrichment_pass(
                &store,
                Arc::new(MemoryFlippingSummarizer {
                    memory: memory.clone(),
                    next_memory: None,
                }),
                DEFAULT_API_BASE,
                true,
                "gpt-6.1-terra",
                Locale::Nl,
                &terra_new_ctx,
                &no_focus,
                &memory_resolver,
            )
            .await;
        assert_eq!(outcome.applied, 1);
        assert!(!outcome.context_changed);
        assert!(!outcome.paused);

        let final_index = store.load();
        assert!(final_index.threads[0].has_fresh_card_for_context(Some(&terra_new_ctx)));
        assert!(
            final_index
                .valid_priorities(&[], Some(&terra_new_ctx))
                .is_some_and(|digest| digest.complete)
        );
        assert_eq!(
            final_index.threads[0].effective_summary(),
            Some("Vernieuwde staat")
        );

        // 5. Switching endpoints, trust mode, or locale MUST invalidate cards
        //    so cards never cross trust boundaries or language settings.
        assert_ne!(
            summarizer_context_key(DEFAULT_API_BASE, true, "gpt-6.1-terra", Locale::Nl, None),
            summarizer_context_key(DEFAULT_API_BASE, false, "gpt-6.1-terra", Locale::Nl, None),
            "trusted OpenAI cards must never match an untrusted custom-live session"
        );
        assert_ne!(
            summarizer_context_key(DEFAULT_API_BASE, true, "gpt-6.1-terra", Locale::Nl, None),
            summarizer_context_key(DEFAULT_API_BASE, true, "gpt-6.1-terra", Locale::En, None),
            "cards from one locale must never match another locale"
        );
        let no_memory: MemoryContextResolver = Arc::new(|| None);
        let custom_endpoint = "http://127.0.0.1:41234";
        let custom_ctx =
            summarizer_context_key(custom_endpoint, false, "gpt-6.1-terra", Locale::Nl, None);
        let mut custom_index = store.load();
        custom_index.threads[0]
            .card
            .as_mut()
            .unwrap()
            .summarized_context = Some(custom_ctx);
        store.save(&custom_index).unwrap();

        let (outcome, needs_cards) = coordinator
            .run_option_a(
                &store,
                source,
                DEFAULT_API_BASE,
                true,
                "gpt-6.1-terra",
                Locale::Nl,
                &no_focus,
                &no_memory,
            )
            .await;
        assert!(outcome.error.is_none());
        assert!(needs_cards);
        assert!(
            store.load().threads[0].card.is_none(),
            "cards from a custom endpoint must be invalidated when switching to OpenAI"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_state_defers_sync_triggers_while_call_is_active() {
        let mut state = IndexState::default();
        // Refresh requested during active call queues pending_refresh without starting.
        assert!(!state.request_refresh(true));
        assert!(state.pending_refresh);
        assert!(!state.syncing);

        // T3 connecting during an active call must not start a sync either.
        assert!(!state.on_t3_connected(true));
        assert!(state.t3_connected);
        assert!(state.pending_refresh);
        assert!(!state.syncing);

        // Another manual refresh during the call still stays queued.
        assert!(!state.request_refresh(true));
        assert!(state.pending_refresh);
        assert!(!state.syncing);

        // Once Idle, take_pending_refresh starts the deferred sync.
        assert!(state.take_pending_refresh(false));
        assert!(state.syncing);
        assert!(!state.pending_refresh);
    }

    struct PausingSummarizer {
        call_active: Arc<AtomicBool>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ThreadSummarizer for PausingSummarizer {
        async fn summarize(&self, input: &ThreadSummaryInput) -> Result<ThreadSummary> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            // Activate a call as soon as the first request starts so remaining
            // queued cards must not launch new requests.
            if n == 1 {
                self.call_active.store(true, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
            Ok(ThreadSummary {
                goal: format!("Doel {}", input.title),
                state: "Klaar".into(),
                action_for_owner: None,
                waiting_for_answer: false,
                ready_for_review_or_settle: false,
                urgency: SummaryUrgency::Low,
                reason: "Ok".into(),
            })
        }
    }

    #[tokio::test]
    async fn running_summarizer_stops_new_requests_on_call_and_saves_completed_cards() {
        let dir = temp_dir("pause-mid-pass");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let mut initial = ThreadIndex::default();
        for i in 1..=8 {
            initial.threads.push(IndexedThread {
                pinned: None,
                thread_id: format!("t{i}"),
                project_id: None,
                project_name: Some("T3 Voice".into()),
                title: format!("Taak {i}"),
                status: "running".into(),
                updated_at: format!("2026-12-17T12:0{i}:00Z"),
                last_read_updated_at: Some(format!("2026-12-17T12:0{i}:00Z")),
                waiting_for_input: false,
                pending_question: None,
                latest_run_status: None,
                pull_requests: Vec::new(),
                last_message_snippet: Some("Tekst".into()),
                card: None,
            });
        }
        store.save(&initial).unwrap();

        let call_active = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let coordinator = IndexCoordinator::with_call_active(call_active.clone());
        let no_focus: FocusProjectsResolver = Arc::new(Vec::new);
        let no_memory: MemoryContextResolver = Arc::new(|| None);
        let pass_ctx = summarizer_context_key(
            DEFAULT_API_BASE,
            true,
            t3voice_live::DEFAULT_SUMMARIZER_MODEL,
            Locale::Nl,
            None,
        );

        let outcome = coordinator
            .run_enrichment_pass(
                &store,
                Arc::new(PausingSummarizer {
                    call_active: call_active.clone(),
                    calls: calls.clone(),
                }),
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &pass_ctx,
                &no_focus,
                &no_memory,
            )
            .await;

        let attempted = calls.load(Ordering::SeqCst);
        assert!(outcome.paused, "pass should report paused");
        assert!(
            (1..=DEFAULT_SUMMARY_CONCURRENCY).contains(&attempted),
            "at most initial in-flight batch should run, got {attempted}"
        );
        assert_eq!(outcome.applied, attempted);
        let saved = store.load();
        let saved_cards = saved
            .threads
            .iter()
            .filter(|t| t.has_fresh_card_for_context(Some(&pass_ctx)))
            .count();
        assert_eq!(
            saved_cards, attempted,
            "already completed cards must be persisted safely on disk"
        );

        // While call is still active, another pass starts zero requests.
        let before = calls.load(Ordering::SeqCst);
        let blocked = coordinator
            .run_enrichment_pass(
                &store,
                Arc::new(PausingSummarizer {
                    call_active: call_active.clone(),
                    calls: calls.clone(),
                }),
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &pass_ctx,
                &no_focus,
                &no_memory,
            )
            .await;
        assert!(blocked.paused);
        assert_eq!(blocked.applied, 0);
        assert_eq!(calls.load(Ordering::SeqCst), before);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn scheduled_enrichment_defers_during_call_and_resumes_on_idle() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        let dir = temp_dir("defer-and-resume");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let mut initial = ThreadIndex::default();
        for i in 1..=2 {
            initial.threads.push(IndexedThread {
                pinned: None,
                thread_id: format!("t{i}"),
                project_id: None,
                project_name: Some("T3 Voice".into()),
                title: format!("Taak {i}"),
                status: "running".into(),
                updated_at: format!("2026-12-17T12:0{i}:00Z"),
                last_read_updated_at: Some(format!("2026-12-17T12:0{i}:00Z")),
                waiting_for_input: false,
                pending_question: None,
                latest_run_status: None,
                pull_requests: Vec::new(),
                last_message_snippet: Some("Tekst".into()),
                card: None,
            });
        }
        store.save(&initial).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_requests = requests.clone();
        let server = tokio::spawn(async move {
            for idx in 1..=2 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                server_requests.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let card = serde_json::json!({
                    "goal": format!("Doel {idx}"),
                    "state": "Actief",
                    "action_for_owner": null,
                    "waiting_for_answer": false,
                    "ready_for_review_or_settle": false,
                    "urgency": "low",
                    "reason": "Ok"
                })
                .to_string();
                let payload = serde_json::json!({
                    "id": format!("resp_{idx}"),
                    "object": "response",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": card }]
                    }]
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });

        let call_active = Arc::new(AtomicBool::new(true));
        let coordinator = IndexCoordinator::with_call_active(call_active.clone());
        let config = SyncConfig {
            api_base: api_base.clone(),
            summarizer_model: t3voice_live::DEFAULT_SUMMARIZER_MODEL.into(),
            real_key_allowed: false,
            secrets: Arc::new(t3voice_core::secrets::MemoryStore::default()),
            focus_resolver: Arc::new(Vec::new),
            memory_resolver: Arc::new(|| None),
            owner_name: t3voice_core::OwnerName::default(),
            locale: Locale::Nl,
        };

        // Scheduling while call is active must not hit the server at all.
        coordinator.schedule_enrichment(store.clone(), config);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "no summarizer HTTP calls may start during an active call"
        );

        // Returning to Idle and calling resume_if_paused runs the deferred enrichment.
        call_active.store(false, Ordering::SeqCst);
        coordinator.resume_if_paused();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if store.load().threads.iter().all(|t| t.card.is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(store.load().threads.iter().all(|t| t.card.is_some()));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct PausingOptionASource {
        call_active: Arc<AtomicBool>,
        call_started: Arc<Notify>,
        project_calls: Arc<std::sync::atomic::AtomicUsize>,
        read_calls: Arc<std::sync::atomic::AtomicUsize>,
        pr_calls: Arc<std::sync::atomic::AtomicUsize>,
        pause_on_snippet: bool,
    }

    #[async_trait::async_trait]
    impl IndexSource for PausingOptionASource {
        async fn projects(&self) -> Result<Vec<ProjectRef>> {
            self.project_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn open_threads(&self) -> Result<Vec<ListedThread>> {
            Ok((1..=6)
                .map(|i| ListedThread {
                    pinned: None,
                    thread_id: format!("t-new-{i}"),
                    project_id: None,
                    title: format!("Nieuwe thread {i}"),
                    status: "running".into(),
                    updated_at: format!("2026-12-17T15:0{i}:00Z"),
                    waiting_for_input: false,
                    pull_requests: Some(vec![t3voice_t3::PullRequestInfo {
                        number: i as u64,
                        repository: Some("example-owner/t3-voice".into()),
                        host: Some("github.com".into()),
                        state: Some("open".into()),
                        checks: None,
                        checks_unverified: false,
                    }]),
                })
                .collect())
        }
        async fn read_thread_snippet(&self, _: &str, _: usize) -> Result<ThreadSnippet> {
            let n = self.read_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.pause_on_snippet && n == 1 {
                self.call_active.store(true, Ordering::SeqCst);
                self.call_started.notify_waiters();
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(ThreadSnippet::default())
        }
        async fn read_pr_status(
            &self,
            _: Option<&str>,
            _: &str,
            _: u64,
        ) -> Result<PullRequestStatus> {
            self.pr_calls.fetch_add(1, Ordering::SeqCst);
            Ok(PullRequestStatus::default())
        }
    }

    #[tokio::test]
    async fn option_a_pauses_before_and_during_snippet_reads_without_clobbering_cache() {
        let dir = temp_dir("option-a-pause");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let mut initial = ThreadIndex::default();
        initial.threads.push(IndexedThread {
            pinned: None,
            thread_id: "t-existing".into(),
            project_id: None,
            project_name: None,
            title: "Bestaand".into(),
            status: "running".into(),
            updated_at: "2026-12-17T10:00:00Z".into(),
            last_read_updated_at: Some("2026-12-17T10:00:00Z".into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: Some("Bestaande tekst".into()),
            card: None,
        });
        store.save(&initial).unwrap();

        let call_active = Arc::new(AtomicBool::new(true));
        let call_started = Arc::new(Notify::new());
        let project_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pr_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let coordinator =
            IndexCoordinator::with_call_signal(call_active.clone(), call_started.clone());
        let no_focus: FocusProjectsResolver = Arc::new(Vec::new);
        let no_memory: MemoryContextResolver = Arc::new(|| None);

        // 1. If a call started right before `sync_open_threads`, zero T3 calls run.
        let (outcome, needs_cards) = coordinator
            .run_option_a(
                &store,
                Arc::new(PausingOptionASource {
                    call_active: call_active.clone(),
                    call_started: call_started.clone(),
                    project_calls: project_calls.clone(),
                    read_calls: read_calls.clone(),
                    pr_calls: pr_calls.clone(),
                    pause_on_snippet: false,
                }),
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &no_focus,
                &no_memory,
            )
            .await;
        assert!(outcome.paused);
        assert!(outcome.error.is_none());
        assert_eq!(outcome.count, Some(1));
        assert!(!needs_cards);
        assert_eq!(project_calls.load(Ordering::SeqCst), 0);

        // 2. If a call starts during snippet reads, the entire `sync_open_threads`
        //    pass aborts immediately (no PR refresh runs, cache is untouched).
        call_active.store(false, Ordering::SeqCst);
        let began = Instant::now();
        let (outcome, needs_cards) = coordinator
            .run_option_a(
                &store,
                Arc::new(PausingOptionASource {
                    call_active: call_active.clone(),
                    call_started: call_started.clone(),
                    project_calls: project_calls.clone(),
                    read_calls: read_calls.clone(),
                    pr_calls: pr_calls.clone(),
                    pause_on_snippet: true,
                }),
                DEFAULT_API_BASE,
                true,
                t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                Locale::Nl,
                &no_focus,
                &no_memory,
            )
            .await;
        assert!(
            began.elapsed() < Duration::from_millis(500),
            "entire sync_open_threads pass must cancel immediately on call start"
        );
        assert!(outcome.paused);
        assert!(outcome.error.is_none());
        assert!(!needs_cards);
        assert_eq!(
            pr_calls.load(Ordering::SeqCst),
            0,
            "PR refresh must never start after snippet read cancellation"
        );
        assert_eq!(
            store.load().threads[0].thread_id,
            "t-existing",
            "existing disk cache must not be overwritten with partial paused sync"
        );

        // 3. `IndexState::on_finished` keeps `pending_refresh = true` without
        //    clobbering the previous healthy `last_synced` timestamp.
        let synced_at = Instant::now();
        let mut state = IndexState {
            t3_connected: true,
            syncing: true,
            last_synced: Some(synced_at),
            ..IndexState::default()
        };
        assert!(state.on_finished(outcome, synced_at + Duration::from_secs(10)));
        assert!(!state.syncing);
        assert!(state.pending_refresh);
        assert_eq!(state.last_synced, Some(synced_at));
        assert!(state.last_error.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct PaginatingOptionASource {
        page1_started: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        page2_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl IndexSource for PaginatingOptionASource {
        async fn projects(&self) -> Result<Vec<ProjectRef>> {
            Ok(Vec::new())
        }
        async fn open_threads(&self) -> Result<Vec<ListedThread>> {
            // Simulate page 1 in flight, followed by a page 2 request if not cancelled.
            if let Some(tx) = self.page1_started.lock().await.take() {
                let _ = tx.send(());
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            self.page2_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        async fn read_thread_snippet(&self, _: &str, _: usize) -> Result<ThreadSnippet> {
            Ok(ThreadSnippet::default())
        }
        async fn read_pr_status(
            &self,
            _: Option<&str>,
            _: &str,
            _: u64,
        ) -> Result<PullRequestStatus> {
            Ok(PullRequestStatus::default())
        }
    }

    #[tokio::test]
    async fn option_a_cancels_inflight_pagination_immediately_when_call_starts() {
        let dir = temp_dir("option-a-cancel-pagination");
        let store = IndexStore::new(dir.join("thread-index.json"));
        let call_active = Arc::new(AtomicBool::new(false));
        let call_started = Arc::new(Notify::new());
        let coordinator =
            IndexCoordinator::with_call_signal(call_active.clone(), call_started.clone());
        let (page1_tx, page1_rx) = tokio::sync::oneshot::channel();
        let page2_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let source = Arc::new(PaginatingOptionASource {
            page1_started: tokio::sync::Mutex::new(Some(page1_tx)),
            page2_calls: page2_calls.clone(),
        });
        let no_focus: FocusProjectsResolver = Arc::new(Vec::new);
        let no_memory: MemoryContextResolver = Arc::new(|| None);

        let task = tokio::spawn({
            let coordinator = coordinator.clone();
            let store = store.clone();
            async move {
                coordinator
                    .run_option_a(
                        &store,
                        source,
                        DEFAULT_API_BASE,
                        true,
                        t3voice_live::DEFAULT_SUMMARIZER_MODEL,
                        Locale::Nl,
                        &no_focus,
                        &no_memory,
                    )
                    .await
            }
        });

        page1_rx.await.unwrap();
        let began = Instant::now();
        call_active.store(true, Ordering::SeqCst);
        call_started.notify_waiters();

        let (outcome, needs_cards) = tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("in-flight open_threads pagination must abort promptly when call starts")
            .unwrap();
        assert!(began.elapsed() < Duration::from_millis(500));
        assert!(outcome.paused);
        assert!(outcome.error.is_none());
        assert!(!needs_cards);
        assert_eq!(
            page2_calls.load(Ordering::SeqCst),
            0,
            "page 2 must never execute after call_active flips true"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
