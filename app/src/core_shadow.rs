//! Optional shadow comparison of Voice's priority ranking with T3 Core's.
//!
//! Off unless `T3VOICE_CORE_SHADOW=1`. When off nothing is built and no
//! request is ever made. When on, a comparison runs in the background after
//! each successful index refresh and right after a changing tool call during a
//! call. It never blocks start-up, dialing or the call loop, never changes
//! what Voice does, and logs one line of kinds and counts: no credential, URL
//! query, ids, titles or thread text.
//!
//! Voice's side is the saved index snapshot, ranked the way live triage ranks
//! it: cards from another summarizer context expired, focus projects scoped
//! to the call's trust mode. No usable snapshot means no comparison.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use t3voice_core::logln;
use t3voice_core::secrets::SecretStore;
use t3voice_t3::core_api::{
    CoreBaseUrl, CoreClient, CoreClientConfig, CoreCredentialSource, CoreShadow, DEFAULT_CORE_URL,
    NotComparable, OverviewQuery, RevisionPin, ShadowOutcome, StoredCoreCredential, VoiceRanking,
    voice_ranking,
};
use t3voice_t3::{IndexStore, MutationHook, ThreadIndex, TriageContextResolver};

/// `1` turns the shadow comparison on. Anything else, or unset, is off.
pub const ENV_ENABLED: &str = "T3VOICE_CORE_SHADOW";
/// Core's loopback base URL, default [`DEFAULT_CORE_URL`].
pub const ENV_URL: &str = "T3VOICE_CORE_URL";
/// The T3 environment (machine) id Voice's index covers. Optional; without
/// it Core must report exactly one machine for a comparison.
pub const ENV_ENVIRONMENT: &str = "T3VOICE_CORE_ENVIRONMENT_ID";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CoreShadowSettings {
    pub enabled: bool,
    pub base_url: String,
    pub environment_id: Option<String>,
}

impl CoreShadowSettings {
    pub fn from_env() -> Self {
        Self::from_vars(|name| std::env::var(name).ok())
    }

    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let var = |name: &str| {
            var(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        Self {
            enabled: var(ENV_ENABLED).as_deref() == Some("1"),
            base_url: var(ENV_URL).unwrap_or_else(|| DEFAULT_CORE_URL.into()),
            environment_id: var(ENV_ENVIRONMENT),
        }
    }
}

/// Receives each outcome. Production logs it; tests collect it.
pub type Report = Arc<dyn Fn(&ShadowOutcome) + Send + Sync>;

/// How far in the future a snapshot's sync time may lie (clock adjustments)
/// before the snapshot counts as invalid.
const MAX_SYNC_CLOCK_SKEW_SECS: u64 = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    IndexRefreshed,
    Mutated,
}

/// The mutation generation when an index sync started; `None` when the
/// shadow comparison is off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncMark(Option<u64>);

/// Cheap to clone; a disabled runner holds nothing and does nothing.
#[derive(Clone, Default)]
pub struct ShadowRunner {
    inner: Option<Arc<Inner>>,
}

struct Inner {
    shadow: CoreShadow,
    store: Option<IndexStore>,
    /// Live triage's `(focus_projects, summarizer_context)` resolver.
    context: TriageContextResolver,
    report: Report,
    running: AtomicBool,
    pending: Mutex<Option<Trigger>>,
    /// Mutation generation and how far Voice's saved index has caught up.
    freshness: Freshness,
    /// Core's revision at the last comparison no mutation overlapped.
    last_revision: Mutex<Option<u64>>,
}

impl ShadowRunner {
    /// The production runner: credential from Voice's secret store under its
    /// own item, outcomes logged. Disabled when the setting is off or the URL
    /// is not loopback.
    pub fn from_settings(
        settings: &CoreShadowSettings,
        secrets: Arc<dyn SecretStore>,
        store: Option<IndexStore>,
        context: TriageContextResolver,
    ) -> Self {
        Self::new(
            settings,
            Arc::new(StoredCoreCredential::new(secrets)),
            store,
            context,
            Arc::new(|outcome: &ShadowOutcome| logln!("core-shadow: {}", outcome.log_line())),
        )
    }

    pub fn new(
        settings: &CoreShadowSettings,
        credentials: Arc<dyn CoreCredentialSource>,
        store: Option<IndexStore>,
        context: TriageContextResolver,
        report: Report,
    ) -> Self {
        if !settings.enabled {
            return Self::default();
        }
        let base = match CoreBaseUrl::parse(&settings.base_url) {
            Ok(base) => base,
            Err(error) => {
                logln!("core-shadow: uit, ongeldige Core-URL ({error:?})");
                return Self::default();
            }
        };
        let Ok(client) = CoreClient::new(CoreClientConfig::new(base)) else {
            logln!("core-shadow: uit, client niet te maken");
            return Self::default();
        };
        let query = OverviewQuery {
            environment_id: settings.environment_id.clone(),
        };
        Self {
            inner: Some(Arc::new(Inner {
                shadow: CoreShadow::new(client, credentials, query),
                store,
                context,
                report,
                running: AtomicBool::new(false),
                pending: Mutex::new(None),
                freshness: Freshness::default(),
                last_revision: Mutex::new(None),
            })),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Call when an index sync starts, before it reads anything; pass the
    /// mark to [`Self::after_index_refresh`] when that sync has saved.
    pub fn sync_started(&self) -> SyncMark {
        SyncMark(
            self.inner
                .as_ref()
                .map(|inner| inner.freshness.generation()),
        )
    }

    /// After Voice saved a fresh index from the sync that `mark` started.
    /// Voice's side counts as current again only when no change landed since
    /// that sync started: a sync that read before a change and saved after it
    /// still predates the change.
    pub fn after_index_refresh(&self, mark: SyncMark) {
        if let (Some(inner), SyncMark(Some(started))) = (&self.inner, mark) {
            inner.freshness.refreshed(started);
        }
        self.trigger(Trigger::IndexRefreshed);
    }

    /// The host hook for changing tool calls; `None` when disabled, so a
    /// disabled runner adds nothing to the call path.
    pub fn mutation_hook(&self) -> Option<MutationHook> {
        let runner = self.clone();
        self.inner.as_ref()?;
        Some(Arc::new(move || {
            if let Some(inner) = &runner.inner {
                inner.freshness.mutated();
            }
            runner.trigger(Trigger::Mutated);
        }))
    }

    /// True while a comparison runs or waits to run.
    #[cfg(test)]
    fn is_busy(&self) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.running.load(Ordering::SeqCst))
    }

    /// Runs at most one comparison at a time; a trigger that arrives while
    /// one runs is kept (latest wins) and runs right after.
    fn trigger(&self, trigger: Trigger) {
        let Some(inner) = &self.inner else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        *lock(&inner.pending) = Some(trigger);
        if inner.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = inner.clone();
        runtime.spawn(async move {
            loop {
                let next = lock(&inner.pending).take();
                match next {
                    Some(trigger) => inner.run_once(trigger).await,
                    None => {
                        inner.running.store(false, Ordering::SeqCst);
                        // A trigger may have landed between `take` and the store.
                        if lock(&inner.pending).is_none()
                            || inner.running.swap(true, Ordering::SeqCst)
                        {
                            break;
                        }
                    }
                }
            }
        });
    }
}

/// Whether Voice's saved index reflects every changing tool call so far.
///
/// `mutations` is bumped by every change; `fresh_generation` is the highest
/// generation a saved index is known to include: the generation at the start
/// of the sync that saved it. Voice's side is fresh only when the two are
/// equal. A refresh only ever raises `fresh_generation` to its own start mark,
/// so a change that lands at any point after that mark (even between a
/// refresh's checks) keeps Voice's side stale; there is no separate flag a
/// refresh could clear after the fact.
#[derive(Default)]
struct Freshness {
    /// Bumped by every mutation. A comparison during which it moved is
    /// voice-stale and leaves `last_revision` alone.
    mutations: AtomicU64,
    /// Generation the saved index includes. Starts at 0 with no mutations,
    /// so before any change Voice's side counts as fresh (the snapshot rules
    /// still decide whether there is a usable snapshot at all).
    fresh_generation: AtomicU64,
}

impl Freshness {
    /// The current mutation generation; also a sync's start mark.
    fn generation(&self) -> u64 {
        self.mutations.load(Ordering::SeqCst)
    }

    fn mutated(&self) {
        self.mutations.fetch_add(1, Ordering::SeqCst);
    }

    /// A sync that started at generation `mark` has saved.
    fn refreshed(&self, mark: u64) {
        self.fresh_generation.fetch_max(mark, Ordering::SeqCst);
    }

    fn is_fresh_at(&self, generation: u64) -> bool {
        self.fresh_generation.load(Ordering::SeqCst) == generation
    }
}

impl Inner {
    async fn run_once(&self, trigger: Trigger) {
        let generation = self.freshness.generation();
        let fresh = self.freshness.is_fresh_at(generation);
        let Some(ranking) = self.voice_ranking(fresh).await else {
            (self.report)(&ShadowOutcome::NotComparable(
                NotComparable::VoiceUnavailable,
            ));
            return;
        };
        let pin = match (trigger, *lock(&self.last_revision)) {
            (Trigger::Mutated, Some(before)) => RevisionPin::ChangedFrom(before),
            _ => RevisionPin::Any,
        };
        let outcome = self.shadow.run(&ranking, pin).await;
        if self.freshness.generation() != generation {
            // A change landed while the snapshot was ranked or Core was asked:
            // neither side is known to be before or after it.
            (self.report)(&ShadowOutcome::NotComparable(NotComparable::VoiceStale {
                revision: outcome.core_revision(),
            }));
            return;
        }
        if let Some(revision) = outcome.core_revision() {
            *lock(&self.last_revision) = Some(revision);
        }
        (self.report)(&outcome);
    }

    /// Voice's ranking of its saved snapshot, resolved like live triage, or
    /// `None` when there is no usable snapshot.
    async fn voice_ranking(&self, fresh: bool) -> Option<VoiceRanking> {
        let store = self.store.clone()?;
        let context = self.context.clone();
        tokio::task::spawn_blocking(move || {
            let index = store.load_snapshot()?;
            rank_snapshot(index, &context, fresh, now_epoch_secs())
        })
        .await
        .ok()
        .flatten()
    }
}

/// Ranks a loaded snapshot the way live triage does. `None` when it was
/// never synced or claims a sync time that is zero or in the future.
fn rank_snapshot(
    mut index: ThreadIndex,
    context: &TriageContextResolver,
    fresh: bool,
    now_secs: u64,
) -> Option<VoiceRanking> {
    let synced_at = index.synced_at_epoch_secs?;
    if synced_at == 0 || synced_at > now_secs.saturating_add(MAX_SYNC_CLOCK_SKEW_SECS) {
        return None;
    }
    let (focus_projects, expected_context) = context();
    index.expire_cards_for_context(expected_context.as_deref());
    Some(voice_ranking(&index, &focus_projects, fresh))
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use t3voice_core::secrets::{KEY_T3_CORE_CLIENT, MemoryStore};
    use t3voice_t3::index::{Card, IndexedThread, Urgency};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpSocket, TcpStream};
    use tokio::sync::{Semaphore, mpsc};

    const CREDENTIAL: &str = "t3c.c-0123456789abcdef.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    /// An in-process Core on an ephemeral 127.0.0.1 port. It answers every
    /// request with an overview of `priorities` at the current `revision`;
    /// when gated it holds each answer until the test adds a permit.
    struct FakeCore {
        url: String,
        revision: Arc<AtomicU64>,
        requests: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        gate: Option<Arc<Semaphore>>,
        arrived: mpsc::UnboundedReceiver<()>,
    }

    impl FakeCore {
        async fn start(revision: u64, priorities: &[(&str, &str)], gated: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let priorities: Vec<String> = priorities
                .iter()
                .enumerate()
                .map(|(i, (id, code))| {
                    format!(
                        r#"{{"rank":{},"thread":{{"environmentId":"mac","threadId":"{id}"}},"projectKey":null,"reason":{{"code":"{code}","summary":"x"}}}}"#,
                        i + 1
                    )
                })
                .collect();
            let priorities = Arc::new(priorities.join(","));
            let revision = Arc::new(AtomicU64::new(revision));
            let requests = Arc::new(AtomicUsize::new(0));
            let in_flight = Arc::new(AtomicUsize::new(0));
            let max_in_flight = Arc::new(AtomicUsize::new(0));
            let gate = gated.then(|| Arc::new(Semaphore::new(0)));
            let (arrived_tx, arrived) = mpsc::unbounded_channel();
            let server = (
                revision.clone(),
                requests.clone(),
                in_flight.clone(),
                max_in_flight.clone(),
                gate.clone(),
            );
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let (revision, requests, in_flight, max_in_flight, gate) = server.clone();
                    let (priorities, arrived_tx) = (priorities.clone(), arrived_tx.clone());
                    tokio::spawn(async move {
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                                return;
                            }
                            head.push(byte[0]);
                        }
                        requests.fetch_add(1, Ordering::SeqCst);
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(now, Ordering::SeqCst);
                        let _ = arrived_tx.send(());
                        if let Some(gate) = gate {
                            gate.acquire().await.unwrap().forget();
                        }
                        let body = format!(
                            r#"{{"revision":{},"generatedAt":"2026-12-18T11:00:00Z","sources":[{{"environmentId":"mac","state":"online","lastReadAt":null,"coverage":"complete"}}],"projectSelection":{{"scope":"all","projectKeys":[]}},"priorities":[{priorities}],"quota":{{"accounts":[]}}}}"#,
                            revision.load(Ordering::SeqCst)
                        );
                        // Out of flight before the answer can reach the client,
                        // so its next request never overlaps this one here.
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
            Self {
                url,
                revision,
                requests,
                max_in_flight,
                gate,
                arrived,
            }
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        /// Waits until the next request reached Core (and, gated, is held).
        async fn next_request(&mut self) {
            tokio::time::timeout(Duration::from_secs(5), self.arrived.recv())
                .await
                .expect("a request")
                .expect("server running");
        }

        /// Lets one held request answer.
        fn release_one(&self) {
            self.gate.as_ref().expect("gated").add_permits(1);
        }
    }

    /// A thread-index file in its own temporary directory, removed on drop.
    struct TempIndex {
        dir: PathBuf,
        store: IndexStore,
    }

    impl TempIndex {
        fn new() -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "t3voice-core-shadow-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let store = IndexStore::new(dir.join("thread-index.json"));
            Self { dir, store }
        }

        /// A snapshot synced just now.
        fn synced(threads: Vec<IndexedThread>) -> Self {
            let index = Self::new();
            index.save(Some(now_epoch_secs()), threads);
            index
        }

        fn save(&self, synced_at: Option<u64>, threads: Vec<IndexedThread>) {
            let index = ThreadIndex {
                synced_at_epoch_secs: synced_at,
                threads,
                ..ThreadIndex::default()
            };
            self.store.save(&index).unwrap();
        }
    }

    impl Drop for TempIndex {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn thread(id: &str, project: Option<&str>) -> IndexedThread {
        IndexedThread {
            pinned: None,
            thread_id: id.into(),
            project_id: None,
            project_name: project.map(str::to_owned),
            title: "Private title".into(),
            status: "running".into(),
            updated_at: "2026-12-18T10:00:00Z".into(),
            last_read_updated_at: Some("2026-12-18T10:00:00Z".into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: None,
            card: None,
        }
    }

    /// A card that would rank `thread` as waiting for Alex's answer, made
    /// in summarizer context `context`.
    fn with_waiting_card(mut thread: IndexedThread, context: &str) -> IndexedThread {
        thread.card = Some(Card {
            goal: "Goal".into(),
            state: "State".into(),
            action_for_owner: None,
            waiting_for_answer: true,
            ready_for_review_or_settle: false,
            urgency: Urgency::Medium,
            reason: "Reason".into(),
            summarized_updated_at: thread.updated_at.clone(),
            summarized_fingerprint: Some(thread.summary_fingerprint()),
            summarized_context: Some(context.into()),
            language: None,
        });
        thread
    }

    fn no_context() -> TriageContextResolver {
        Arc::new(|| (Vec::new(), None))
    }

    fn settings(enabled: bool, url: &str) -> CoreShadowSettings {
        CoreShadowSettings {
            enabled,
            base_url: url.into(),
            environment_id: None,
        }
    }

    fn runner_with(
        settings: &CoreShadowSettings,
        store: Option<IndexStore>,
        context: TriageContextResolver,
    ) -> (ShadowRunner, mpsc::UnboundedReceiver<ShadowOutcome>) {
        let secrets = Arc::new(MemoryStore::default());
        secrets.set(KEY_T3_CORE_CLIENT, CREDENTIAL).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let runner = ShadowRunner::new(
            settings,
            Arc::new(StoredCoreCredential::new(secrets)),
            store,
            context,
            Arc::new(move |outcome: &ShadowOutcome| {
                let _ = tx.send(outcome.clone());
            }),
        );
        (runner, rx)
    }

    fn runner_for(
        settings: &CoreShadowSettings,
        index: &TempIndex,
    ) -> (ShadowRunner, mpsc::UnboundedReceiver<ShadowOutcome>) {
        runner_with(settings, Some(index.store.clone()), no_context())
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<ShadowOutcome>) -> ShadowOutcome {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("an outcome")
            .expect("open channel")
    }

    async fn until_idle(runner: &ShadowRunner) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while runner.is_busy() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the runner goes idle");
    }

    fn voice_stale(revision: u64) -> ShadowOutcome {
        ShadowOutcome::NotComparable(NotComparable::VoiceStale {
            revision: Some(revision),
        })
    }

    #[test]
    fn the_setting_is_off_by_default() {
        let off = CoreShadowSettings::from_vars(|_| None);
        assert_eq!(
            off,
            CoreShadowSettings {
                enabled: false,
                base_url: DEFAULT_CORE_URL.into(),
                environment_id: None,
            }
        );
        for value in ["0", "true", "yes", " "] {
            let settings =
                CoreShadowSettings::from_vars(|name| (name == ENV_ENABLED).then(|| value.into()));
            assert!(!settings.enabled, "{value:?}");
        }
        let on = CoreShadowSettings::from_vars(|name| match name {
            ENV_ENABLED => Some("1".into()),
            ENV_URL => Some("http://127.0.0.1:5000".into()),
            ENV_ENVIRONMENT => Some("mac".into()),
            _ => None,
        });
        assert!(on.enabled);
        assert_eq!(on.base_url, "http://127.0.0.1:5000");
        assert_eq!(on.environment_id.as_deref(), Some("mac"));
    }

    #[tokio::test]
    async fn setting_off_makes_zero_requests() {
        let core = FakeCore::start(4, &[], false).await;
        let index = TempIndex::synced(Vec::new());
        let (runner, mut rx) = runner_for(&settings(false, &core.url), &index);
        assert!(!runner.is_enabled());
        assert!(runner.mutation_hook().is_none());
        assert_eq!(runner.sync_started(), SyncMark::default());
        runner.after_index_refresh(runner.sync_started());
        runner.after_index_refresh(runner.sync_started());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(core.requests(), 0);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_non_loopback_url_disables_the_runner() {
        let index = TempIndex::synced(Vec::new());
        let (runner, _rx) = runner_for(&settings(true, "http://192.168.1.2:4317"), &index);
        assert!(!runner.is_enabled());
    }

    #[tokio::test]
    async fn refresh_then_mutation_compare_in_the_background() {
        let core = FakeCore::start(4, &[], false).await;
        let index = TempIndex::synced(Vec::new());
        let (runner, mut rx) = runner_for(&settings(true, &core.url), &index);
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(
            next(&mut rx).await,
            ShadowOutcome::Equal {
                revision: 4,
                compared: 0
            }
        );
        // Core is still at revision 4 after the change: not caught up yet.
        (runner.mutation_hook().unwrap())();
        assert_eq!(
            next(&mut rx).await,
            ShadowOutcome::NotComparable(NotComparable::RevisionUnchanged { revision: 4 })
        );
        assert_eq!(core.requests(), 2);
    }

    /// A loopback port that is ours but has no listener: it is the local end
    /// of an open connection, so a new connection to it is refused at once.
    /// Held for the whole test, so nothing else can take the port.
    async fn refusing_port() -> ((TcpListener, TcpStream, TcpStream), u16) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = TcpSocket::new_v4().unwrap();
        socket
            .bind(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .unwrap();
        let port = socket.local_addr().unwrap().port();
        let (local, accepted) = tokio::join!(
            socket.connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        ((listener, local.unwrap(), accepted.unwrap().0), port)
    }

    #[tokio::test]
    async fn core_down_is_swallowed_into_not_comparable() {
        let (_held, port) = refusing_port().await;
        let index = TempIndex::synced(Vec::new());
        let (runner, mut rx) =
            runner_for(&settings(true, &format!("http://127.0.0.1:{port}")), &index);
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(
            next(&mut rx).await.log_line(),
            "not-comparable reason=core-connection-refused"
        );
    }

    #[tokio::test]
    async fn no_usable_index_snapshot_is_voice_unavailable_and_sends_nothing() {
        let core = FakeCore::start(4, &[], false).await;
        let unavailable = ShadowOutcome::NotComparable(NotComparable::VoiceUnavailable);

        // No store at all.
        let (runner, mut rx) = runner_with(&settings(true, &core.url), None, no_context());
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(next(&mut rx).await, unavailable);

        let index = TempIndex::new();
        let (runner, mut rx) = runner_for(&settings(true, &core.url), &index);
        // Missing file.
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(next(&mut rx).await, unavailable);
        // Corrupt file.
        std::fs::write(index.store.path(), b"{not json").unwrap();
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(next(&mut rx).await, unavailable);
        // Incompatible schema version.
        std::fs::write(index.store.path(), br#"{"version":999,"threads":[]}"#).unwrap();
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(next(&mut rx).await, unavailable);
        // Never synced, a zero sync time, a sync time in the future.
        for synced_at in [
            None,
            Some(0),
            Some(now_epoch_secs() + MAX_SYNC_CLOCK_SKEW_SECS + 3600),
        ] {
            index.save(synced_at, Vec::new());
            runner.after_index_refresh(runner.sync_started());
            assert_eq!(next(&mut rx).await, unavailable, "{synced_at:?}");
        }

        // The load task fails (here: the context resolver panics in it).
        let index = TempIndex::synced(Vec::new());
        let (runner, mut rx) = runner_with(
            &settings(true, &core.url),
            Some(index.store.clone()),
            Arc::new(|| panic!("resolver failed")),
        );
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(next(&mut rx).await, unavailable);

        assert_eq!(core.requests(), 0, "nothing is compared, nothing is sent");
    }

    #[test]
    fn the_snapshot_is_ranked_with_live_triages_context_and_focus() {
        let now = 1_800_000_000;
        let index = ThreadIndex {
            synced_at_epoch_secs: Some(now - 60),
            threads: vec![
                with_waiting_card(thread("a", None), "old-context"),
                thread("b", Some("Focus")),
            ],
            ..ThreadIndex::default()
        };
        let pairs = |ranking: VoiceRanking| -> Vec<(String, String)> {
            ranking
                .entries
                .into_iter()
                .map(|e| (e.thread_id, e.category))
                .collect()
        };
        let pair = |id: &str, code: &str| (id.to_owned(), code.to_owned());

        // As live triage: a card from another summarizer context is expired
        // and the focus projects come from the same resolver.
        let live: TriageContextResolver =
            Arc::new(|| (vec!["Focus".to_owned()], Some("new-context".to_owned())));
        let ranking = rank_snapshot(index.clone(), &live, true, now).unwrap();
        assert!(ranking.fresh);
        assert_eq!(
            pairs(ranking),
            vec![pair("b", "focus-open"), pair("a", "open")]
        );

        // Same context: the card counts. No focus: `b` is just open.
        let same: TriageContextResolver = Arc::new(|| (Vec::new(), Some("old-context".to_owned())));
        assert_eq!(
            pairs(rank_snapshot(index.clone(), &same, false, now).unwrap()),
            vec![pair("a", "waiting-for-answer"), pair("b", "open")]
        );

        let mut never_synced = index;
        never_synced.synced_at_epoch_secs = None;
        assert_eq!(rank_snapshot(never_synced, &live, true, now), None);
    }

    #[tokio::test]
    async fn the_live_context_decides_equality_end_to_end() {
        let core = FakeCore::start(2, &[("b", "focus-open"), ("a", "open")], false).await;
        let index = TempIndex::synced(vec![
            with_waiting_card(thread("a", None), "old-context"),
            thread("b", Some("Focus")),
        ]);
        let (runner, mut rx) = runner_with(
            &settings(true, &core.url),
            Some(index.store.clone()),
            Arc::new(|| (vec!["Focus".to_owned()], Some("new-context".to_owned()))),
        );
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(
            next(&mut rx).await,
            ShadowOutcome::Equal {
                revision: 2,
                compared: 2
            }
        );
    }

    #[tokio::test]
    async fn a_mutation_during_a_request_is_voice_stale_and_keeps_the_earlier_revision() {
        let mut core = FakeCore::start(4, &[], true).await;
        let index = TempIndex::synced(Vec::new());
        let (runner, mut rx) = runner_for(&settings(true, &core.url), &index);
        let mutated = runner.mutation_hook().unwrap();

        runner.after_index_refresh(runner.sync_started());
        core.next_request().await;
        core.release_one();
        assert_eq!(
            next(&mut rx).await,
            ShadowOutcome::Equal {
                revision: 4,
                compared: 0
            }
        );

        // Core moves on and Voice refreshes; while that request is out, a
        // change lands. Without the check this would report equal at 5.
        core.revision.store(5, Ordering::SeqCst);
        runner.after_index_refresh(runner.sync_started());
        core.next_request().await;
        mutated();
        core.release_one();
        assert_eq!(next(&mut rx).await, voice_stale(5));

        // The queued comparison for the change is still pinned to revision 4,
        // so Core's 5 counts as caught up (not `revision-unchanged`), and
        // Voice's index predates the change.
        core.next_request().await;
        core.release_one();
        assert_eq!(next(&mut rx).await, voice_stale(5));
        until_idle(&runner).await;
        assert_eq!(core.requests(), 3);
    }

    #[tokio::test]
    async fn a_sync_that_started_before_a_change_leaves_voice_stale() {
        let core = FakeCore::start(4, &[], false).await;
        let index = TempIndex::synced(Vec::new());
        let (runner, mut rx) = runner_for(&settings(true, &core.url), &index);
        let mutated = runner.mutation_hook().unwrap();

        // A sync reads T3, then a change lands before it has saved.
        let started_before = runner.sync_started();
        mutated();
        assert_eq!(next(&mut rx).await, voice_stale(4));
        until_idle(&runner).await;

        // That sync's save does not make Voice current: it predates the change.
        runner.after_index_refresh(started_before);
        assert_eq!(next(&mut rx).await, voice_stale(4));
        until_idle(&runner).await;

        // A sync that started after the change does.
        runner.after_index_refresh(runner.sync_started());
        assert_eq!(
            next(&mut rx).await,
            ShadowOutcome::Equal {
                revision: 4,
                compared: 0
            }
        );
        until_idle(&runner).await;
        assert!(rx.try_recv().is_err(), "no further outcome");
    }

    #[test]
    fn freshness_follows_sync_marks_not_refresh_order() {
        let freshness = Freshness::default();
        let current = |f: &Freshness| f.is_fresh_at(f.generation());
        // No mutations yet: fresh, and a first refresh keeps it so.
        assert!(current(&freshness));
        freshness.refreshed(freshness.generation());
        assert!(current(&freshness));

        // Mark taken, then a change, then that refresh finishes: stale. This
        // is the interleaving where a load-compare-store flag was cleared.
        let mark = freshness.generation();
        freshness.mutated();
        freshness.refreshed(mark);
        assert!(!current(&freshness));

        // A refresh that started after the change makes it fresh again.
        let after = freshness.generation();
        freshness.refreshed(after);
        assert!(current(&freshness));

        // An older sync finishing late never lowers it.
        let old = freshness.generation();
        freshness.mutated();
        let newer = freshness.generation();
        freshness.refreshed(newer);
        freshness.refreshed(old);
        assert!(current(&freshness));

        // A change after the last refresh: stale until the next one.
        freshness.mutated();
        assert!(!current(&freshness));
    }

    #[tokio::test]
    async fn a_burst_runs_one_request_at_a_time_with_one_queued() {
        let mut core = FakeCore::start(4, &[], true).await;
        let index = TempIndex::synced(Vec::new());
        let (runner, mut rx) = runner_for(&settings(true, &core.url), &index);
        let mutated = runner.mutation_hook().unwrap();

        runner.after_index_refresh(runner.sync_started());
        core.next_request().await;
        core.release_one();
        assert_eq!(
            next(&mut rx).await,
            ShadowOutcome::Equal {
                revision: 4,
                compared: 0
            }
        );

        runner.after_index_refresh(runner.sync_started());
        core.next_request().await;
        // A burst while that request is held; Core's revision advances and
        // the last trigger is a change.
        for _ in 0..10 {
            runner.after_index_refresh(runner.sync_started());
            mutated();
        }
        core.revision.store(5, Ordering::SeqCst);
        tokio::task::yield_now().await;
        assert_eq!(core.requests(), 2, "the burst waits for the active request");

        core.release_one();
        assert_eq!(next(&mut rx).await, voice_stale(5));
        core.next_request().await;
        core.release_one();
        // One queued comparison for the whole burst, after Core advanced.
        assert_eq!(next(&mut rx).await, voice_stale(5));
        until_idle(&runner).await;

        assert_eq!(core.requests(), 3, "one active plus one queued");
        assert_eq!(core.max_in_flight.load(Ordering::SeqCst), 1);
        assert!(rx.try_recv().is_err(), "no further outcome");
    }
}
