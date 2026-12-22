//! Local persistent cache of open T3 Code threads, deterministic priority
//! sorting, and incremental synchronization on `updated_at`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use t3voice_core::redact::{contains_credential, redact_text};
use t3voice_core::{Error, Locale, ProjectRef, Result, active_locale, logln, t, tf};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// Optional environment variable overriding the cache file path.
pub const CACHE_ENV: &str = "T3VOICE_THREAD_INDEX_PATH";
/// Default cache location relative to `$HOME`.
pub const DEFAULT_RELATIVE_PATH: &str = "Library/Application Support/T3 Voice/thread-index.json";
/// On-disk schema version. Incompatible versions are discarded cleanly.
pub const CACHE_VERSION: u32 = 1;
/// Maximum number of concurrent `t3_thread_read` / PR status requests.
pub const DEFAULT_READ_CONCURRENCY: usize = 4;
/// Maximum number of concurrent AI card summarizations.
pub const DEFAULT_SUMMARY_CONCURRENCY: usize = 3;
/// Maximum character length requested per message item for Option A snippets.
pub const MAX_SNIPPET_CHARS: usize = 400;
/// Default character budget for the silent GPT-Live startup briefing (stays well
/// below the 400-token conservative append budget and 500-byte BPE upper bound).
pub const LIVE_BRIEFING_MAX_CHARS: usize = 480;
/// Maximum character length of a full `t3_triage` output (stays well below
/// `T3Host`'s 20,000-char `RESULT_LIMIT`).
pub const TRIAGE_MAX_CHARS: usize = 18_500;
/// Age threshold after which the cached thread index is marked stale (10 minutes,
/// twice the 5-minute idle background refresh interval).
pub const INDEX_STALE_AFTER_SECS: u64 = 10 * 60;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Urgency assigned to a thread card by the background summarizer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Urgency {
    High,
    Medium,
    Low,
}

impl Urgency {
    /// Canonical lowercase label (`high`, `medium`, `low`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

/// Structured background summary generated for a single thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredCard")]
pub struct Card {
    pub goal: String,
    pub state: String,
    /// Action expected from the owner, or `None` if nothing is needed right now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_for_owner: Option<String>,
    /// Explicit flag: true when the owner must answer a question, decide, or approve.
    #[serde(default)]
    pub waiting_for_answer: bool,
    /// Explicit flag: true when finished work is ready to review, merge, or settle.
    #[serde(default)]
    pub ready_for_review_or_settle: bool,
    pub urgency: Urgency,
    pub reason: String,
    /// The thread's `updated_at` value at the time this card was generated.
    pub summarized_updated_at: String,
    /// Hash of the thread's summary inputs (snippet, pending question, status,
    /// PR state/checks) at the time this card was generated, so a retried read
    /// or PR check update invalidates stale cards even when `updated_at` stayed
    /// the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarized_fingerprint: Option<String>,
    /// Compact summarizer configuration key (model, prompt version, and short
    /// memory-context hash) used when this card was generated, so changing the
    /// summarizer model, prompt criteria, or the owner's memory invalidates cached
    /// cards automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarized_context: Option<String>,
    /// Canonical BCP-47 locale tag in which this card's text was written, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

/// A [`Card`] as an index file holds it. The action is read from
/// `action_for_owner` only; any other field is ignored and not written back.
#[derive(Deserialize)]
struct StoredCard {
    goal: String,
    state: String,
    #[serde(default)]
    action_for_owner: Option<String>,
    #[serde(default)]
    waiting_for_answer: bool,
    #[serde(default)]
    ready_for_review_or_settle: bool,
    urgency: Urgency,
    reason: String,
    summarized_updated_at: String,
    #[serde(default)]
    summarized_fingerprint: Option<String>,
    #[serde(default)]
    summarized_context: Option<String>,
    #[serde(default)]
    language: Option<String>,
}

impl From<StoredCard> for Card {
    fn from(stored: StoredCard) -> Self {
        Self {
            goal: stored.goal,
            state: stored.state,
            action_for_owner: stored.action_for_owner,
            waiting_for_answer: stored.waiting_for_answer,
            ready_for_review_or_settle: stored.ready_for_review_or_settle,
            urgency: stored.urgency,
            reason: stored.reason,
            summarized_updated_at: stored.summarized_updated_at,
            summarized_fingerprint: stored.summarized_fingerprint,
            summarized_context: stored.summarized_context,
            language: stored.language,
        }
    }
}

fn short_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Normalizes an HTTP(S) endpoint URL for cache-key hashing: lowercases only
/// scheme and authority (host/port) and trims trailing slashes, while
/// preserving path case (since HTTP paths such as `/TeamA` vs `/teama` are
/// case-sensitive).
fn normalize_endpoint_key(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let scheme_lower = scheme.to_ascii_lowercase();
        match rest.find('/') {
            Some(slash) => {
                let authority_lower = rest[..slash].to_ascii_lowercase();
                let path = &rest[slash..];
                format!("{scheme_lower}://{authority_lower}{path}")
            }
            None => format!("{scheme_lower}://{}", rest.to_ascii_lowercase()),
        }
    } else {
        trimmed.to_owned()
    }
}

/// Builds a compact, deterministic invalidation key combining a short SHA-256
/// hash of the normalized Responses endpoint, the summarizer model, prompt
/// version, and a short SHA-256 hash of the optional memory context (without
/// storing raw endpoints or memory text in `thread-index.json`).
pub fn summary_context_key(
    endpoint: &str,
    model: &str,
    prompt_version: &str,
    memory_context: Option<&str>,
) -> String {
    let endpoint_norm = normalize_endpoint_key(endpoint);
    let endpoint_tag = if endpoint_norm.is_empty() {
        "none".to_owned()
    } else {
        short_hash(&endpoint_norm)
    };
    let model = model.trim();
    let prompt_version = prompt_version.trim();
    let memory_tag = match memory_context.map(str::trim).filter(|m| !m.is_empty()) {
        Some(memory) => short_hash(memory),
        None => "none".to_owned(),
    };
    format!("{endpoint_tag}|{model}|{prompt_version}|{memory_tag}")
}

fn default_true() -> bool {
    true
}

/// Pull request metadata associated with an open thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestInfo {
    pub number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<String>,
    /// True when the latest sync could not verify live PR checks (e.g.
    /// `read_pr_status` failed or returned incomplete checks), so any cached
    /// `checks` value may be stale. Defaults to `true` when deserializing legacy
    /// v1 caches that did not record verification status.
    #[serde(default = "default_true")]
    pub checks_unverified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl PullRequestInfo {
    /// True when the PR is open (or its state is unknown/omitted on a linked PR).
    pub fn is_open(&self) -> bool {
        self.state
            .as_deref()
            .is_none_or(|state| state.eq_ignore_ascii_case("open"))
    }

    /// True when CI checks on an open PR are verified as failing.
    /// Unverified cached checks are excluded so a failed PR refresh cannot
    /// present a PR that already turned green as confirmed broken.
    pub fn has_failing_checks(&self) -> bool {
        !self.checks_unverified
            && self.is_open()
            && self.checks.as_deref().is_some_and(|checks| {
                matches!(
                    checks.to_ascii_lowercase().as_str(),
                    "failing" | "failed" | "failure" | "error"
                )
            })
    }
}

/// Live PR state and check summary fetched via `pull_request_read` (or `gh` fallback).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullRequestStatus {
    pub state: Option<String>,
    pub checks: Option<String>,
    /// True when the upstream check response was partial/incomplete.
    pub checks_incomplete: bool,
}

/// One open (unsettled, unsnoozed) thread stored in the local cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedThread {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    pub thread_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    pub title: String,
    pub status: String,
    pub updated_at: String,
    /// The `updated_at` revision that was last successfully read via
    /// `t3_thread_read`. Absent or older than `updated_at` when a read failed
    /// so the next sync retries automatically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_read_updated_at: Option<String>,
    #[serde(default)]
    pub waiting_for_input: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_question: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_run_status: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull_requests: Vec<PullRequestInfo>,
    /// Option A fallback: newest message snippet from `t3_thread_read`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_snippet: Option<String>,
    /// Option B enrichment: structured card generated in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<Card>,
}

impl IndexedThread {
    /// Deterministic fingerprint of every field that feeds card generation or
    /// card-driven priority. Changes whenever the snippet, pending question,
    /// run status, or PR check state changes.
    pub fn summary_fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        let feed = |hasher: &mut Sha256, tag: &str, value: &str| {
            hasher.update(tag.as_bytes());
            hasher.update([0]);
            hasher.update(value.as_bytes());
            hasher.update([0xff]);
        };
        feed(&mut hasher, "updated_at", &self.updated_at);
        feed(&mut hasher, "title", &self.title);
        feed(
            &mut hasher,
            "project",
            self.project_name
                .as_deref()
                .or(self.project_id.as_deref())
                .unwrap_or(""),
        );
        feed(&mut hasher, "status", &self.status);
        feed(
            &mut hasher,
            "waiting",
            if self.waiting_for_input { "1" } else { "0" },
        );
        feed(
            &mut hasher,
            "question",
            self.pending_question.as_deref().unwrap_or(""),
        );
        feed(
            &mut hasher,
            "run",
            self.latest_run_status.as_deref().unwrap_or(""),
        );
        feed(
            &mut hasher,
            "snippet",
            self.last_message_snippet.as_deref().unwrap_or(""),
        );
        let mut prs: Vec<_> = self
            .pull_requests
            .iter()
            .map(|pr| {
                (
                    pr.repository.as_deref().unwrap_or(""),
                    pr.number,
                    pr.state.as_deref().unwrap_or(""),
                    pr.checks.as_deref().unwrap_or(""),
                    pr.checks_unverified,
                )
            })
            .collect();
        prs.sort_unstable();
        for (repo, num, state, checks, unverified) in prs {
            let unverified_flag = if unverified { "1" } else { "0" };
            feed(
                &mut hasher,
                "pr",
                &format!("{repo}#{num}:{state}:{checks}:{unverified_flag}"),
            );
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(32);
        for byte in &digest[..16] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    /// True when the latest `updated_at` revision was successfully read via
    /// `t3_thread_read`.
    pub fn has_fresh_read(&self) -> bool {
        self.last_read_updated_at.as_deref() == Some(self.updated_at.as_str())
    }

    /// True when this thread has an AI card matching both its current
    /// `updated_at` and its current [`Self::summary_fingerprint`]. Cards
    /// without a fingerprint (e.g. from older caches) are treated as stale so
    /// CI or snippet transitions can never leave an outdated card active.
    pub fn has_fresh_card(&self) -> bool {
        self.card.as_ref().is_some_and(|card| {
            card.summarized_updated_at == self.updated_at
                && card.summarized_fingerprint.as_deref()
                    == Some(self.summary_fingerprint().as_str())
        })
    }

    /// True when this thread has a fresh card that also matches
    /// `expected_context` (model + prompt version + memory hash) when provided.
    pub fn has_fresh_card_for_context(&self, expected_context: Option<&str>) -> bool {
        self.has_fresh_card()
            && match expected_context {
                Some(expected) => self
                    .card
                    .as_ref()
                    .is_some_and(|card| card.summarized_context.as_deref() == Some(expected)),
                None => true,
            }
    }

    /// True when at least one linked pull request is open.
    pub fn has_open_pr(&self) -> bool {
        self.pull_requests.iter().any(PullRequestInfo::is_open)
    }

    /// True when at least one open pull request has failing checks.
    pub fn has_failing_pr_checks(&self) -> bool {
        self.pull_requests
            .iter()
            .any(PullRequestInfo::has_failing_checks)
    }

    /// Best available summary text: fresh AI card state (Option B) or last
    /// message snippet (Option A fallback).
    pub fn effective_summary(&self) -> Option<&str> {
        if self.has_fresh_card()
            && let Some(card) = self.card.as_ref()
            && !card.state.trim().is_empty()
        {
            return Some(card.state.as_str());
        }
        self.last_message_snippet
            .as_deref()
            .filter(|snippet| !snippet.trim().is_empty())
    }
}

/// On-disk thread index cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadIndex {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at_epoch_secs: Option<u64>,
    #[serde(default)]
    pub threads: Vec<IndexedThread>,
    /// Priority digest precomputed at index refresh (see
    /// [`ThreadIndex::refresh_priorities`]). Only trusted while its `key`
    /// still matches the current threads, focus projects, and summarizer context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priorities: Option<PriorityDigest>,
}

impl Default for ThreadIndex {
    fn default() -> Self {
        Self {
            version: CACHE_VERSION,
            synced_at_epoch_secs: None,
            threads: Vec::new(),
            priorities: None,
        }
    }
}

/// Number of top threads named in the priority digest and briefing.
pub const PRIORITY_TOP_N: usize = 5;

/// Open-thread count for one project in a [`PriorityDigest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectCount {
    pub project: String,
    pub count: usize,
}

/// Deterministic priority overview computed at index refresh from the cached
/// threads, enriched cards (which already weigh the owner's memory), focus
/// projects, and urgency. Stores only thread ids and counts (no extra text),
/// so it adds no new private content to `thread-index.json` and needs no
/// extra (paid) model calls.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorityDigest {
    /// Hash over thread revisions, cards, focus projects, and summarizer
    /// context; any change invalidates the digest.
    pub key: String,
    /// True when every thread was read at its latest revision and carries a
    /// fresh card for the summarizer context used at refresh.
    pub complete: bool,
    /// Open threads per project, largest first.
    pub per_project: Vec<ProjectCount>,
    /// Conservative, advisory-only candidates for settling (finished,
    /// low-urgency, no open PR, no question, no action, not failing, not in a
    /// focus project, fully enriched). Never settled automatically.
    pub close_candidates: Vec<String>,
}

impl ThreadIndex {
    fn with_pin_count(&self, status: String) -> String {
        let count = self.threads.iter().try_fold(0usize, |n, thread| {
            thread.pinned.map(|pinned| n + usize::from(pinned))
        });
        match count {
            Some(n) => format!("{status}; pinnedOpenLocal={n}"),
            None => status,
        }
    }

    /// Returns references to all indexed threads in deterministic priority order.
    pub fn sorted(&self, focus_projects: &[String]) -> Vec<&IndexedThread> {
        let mut refs: Vec<&IndexedThread> = self.threads.iter().collect();
        refs.sort_by(|a, b| compare_threads(a, b, focus_projects));
        refs
    }

    /// Sorts `self.threads` in place using the deterministic priority rules.
    pub fn sort_in_place(&mut self, focus_projects: &[String]) {
        sort_threads(&mut self.threads, focus_projects);
    }

    // The stored thread order is the ranking. Cover both it and the derived
    // values so an edited or partially restored cache cannot claim completeness.
    fn priority_key(
        &self,
        focus: &[String],
        context: Option<&str>,
        digest: &PriorityDigest,
    ) -> Option<String> {
        let data = (
            &self.threads,
            focus,
            context,
            digest.complete,
            &digest.per_project,
            &digest.close_candidates,
        );
        serde_json::to_string(&data)
            .ok()
            .map(|json| short_hash(&json))
    }

    /// Recomputes the deterministic priority order and stores a
    /// [`PriorityDigest`] (total, per-project counts, top five, conservative
    /// close candidates). Called on every index refresh save; uses only local
    /// data, so it never triggers extra model calls.
    pub fn refresh_priorities(
        &mut self,
        focus_projects: &[String],
        expected_context: Option<&str>,
    ) {
        self.sort_in_place(focus_projects);
        let mut complete = !self.threads.is_empty()
            && self.threads.iter().all(|thread| {
                thread.has_fresh_read() && thread.has_fresh_card_for_context(expected_context)
            });
        let mut projects = HashMap::new();
        let mut titles = HashMap::new();
        for thread in &self.threads {
            *titles
                .entry(candidate_title(thread).to_lowercase())
                .or_insert(0) += 1;
            let name = project_label(thread);
            let key = thread
                .project_id
                .as_deref()
                .map_or_else(|| (None, name.clone()), |id| (Some(id), String::new()));
            let entry = projects.entry(key).or_insert_with(|| ProjectCount {
                project: name.clone(),
                count: 0,
            });
            complete &= entry.project == name;
            entry.count += 1;
        }
        let mut counts: Vec<_> = projects.into_values().collect();
        let mut labels = HashSet::new();
        complete &= counts
            .iter()
            .all(|entry| labels.insert(short_project_name(&entry.project).to_lowercase()));
        counts.sort_by(|a, b| b.count.cmp(&a.count).then(a.project.cmp(&b.project)));
        let close_candidates = self
            .threads
            .iter()
            .filter(|thread| is_close_candidate(thread, focus_projects, expected_context))
            .filter(|thread| {
                let title = candidate_title(thread);
                let unique = !title.is_empty() && titles[&title.to_lowercase()] == 1;
                complete &= unique;
                unique
            })
            .map(|thread| thread.thread_id.clone())
            .collect();
        let mut digest = PriorityDigest {
            complete,
            per_project: counts,
            close_candidates,
            ..Default::default()
        };
        self.priorities = self
            .priority_key(focus_projects, expected_context, &digest)
            .map(|key| {
                digest.key = key;
                digest
            });
    }

    /// The stored digest when it still matches the current threads, focus
    /// projects, and summarizer context; `None` when absent or outdated.
    pub fn valid_priorities(
        &self,
        focus_projects: &[String],
        expected_context: Option<&str>,
    ) -> Option<&PriorityDigest> {
        self.priorities.as_ref().filter(|digest| {
            self.priority_key(focus_projects, expected_context, digest)
                .as_ref()
                == Some(&digest.key)
        })
    }

    /// Clears any cached card whose `summarized_context` does not match
    /// `expected_context` (when `Some`), returning how many cards were expired.
    /// Used on both sync and read paths so stale-context cards never drive
    /// ranking or spoken output if regeneration hasn't finished or fails.
    pub fn expire_cards_for_context(&mut self, expected_context: Option<&str>) -> usize {
        let Some(expected) = expected_context else {
            return 0;
        };
        let mut expired = 0;
        for thread in &mut self.threads {
            if thread.card.is_some() && !thread.has_fresh_card_for_context(Some(expected)) {
                thread.card = None;
                expired += 1;
            }
        }
        expired
    }

    /// Applies fresh AI cards onto `self` only when the thread still exists and
    /// both `updated_at` and `summary_fingerprint` still match the card.
    pub fn apply_cards(
        &mut self,
        cards: HashMap<String, Card>,
        focus_projects: &[String],
    ) -> usize {
        self.apply_cards_for_context(cards, focus_projects, None)
    }

    /// Applies fresh AI cards onto `self` when `updated_at`,
    /// `summary_fingerprint`, and (if supplied) `expected_context` match.
    pub fn apply_cards_for_context(
        &mut self,
        cards: HashMap<String, Card>,
        focus_projects: &[String],
        expected_context: Option<&str>,
    ) -> usize {
        let mut applied = 0;
        for thread in &mut self.threads {
            let Some(card) = cards.get(&thread.thread_id) else {
                continue;
            };
            let context_matches = match expected_context {
                Some(expected) => card.summarized_context.as_deref() == Some(expected),
                None => true,
            };
            if context_matches
                && card.summarized_updated_at == thread.updated_at
                && card.summarized_fingerprint.as_deref()
                    == Some(thread.summary_fingerprint().as_str())
            {
                thread.card = Some(sanitize_card(card.clone()));
                applied += 1;
            }
        }
        if applied > 0 {
            self.sort_in_place(focus_projects);
        }
        applied
    }

    /// Remaining freshness window in seconds for a non-empty, currently fresh
    /// snapshot, or `None` if the snapshot is empty or already stale.
    pub fn fresh_remaining_secs(&self, now_secs: u64) -> Option<u64> {
        if self.threads.is_empty() {
            return None;
        }
        let synced_at = self.synced_at_epoch_secs?;
        let age = now_secs.saturating_sub(synced_at);
        if age <= INDEX_STALE_AFTER_SECS {
            Some((INDEX_STALE_AFTER_SECS - age).max(1))
        } else {
            None
        }
    }

    /// Single source of truth for whether an unverified PR can safely use the
    /// live `pull_request_read` -> `gh` fallback without cross-host ambiguity.
    fn can_live_check_pr(&self, pr: &PullRequestInfo) -> bool {
        pr.repository
            .as_deref()
            .map(str::trim)
            .filter(|repo| !repo.is_empty())
            .is_some_and(|repo| self.is_verified_github_pr(repo, pr.number))
    }

    /// Returns `(has_github_unverified, has_other_unverified)` across open PRs
    /// whose check status could not be verified during the latest sync.
    fn unverified_pr_breakdown(&self) -> (bool, bool) {
        let mut github = false;
        let mut other = false;
        for pr in self
            .threads
            .iter()
            .flat_map(|thread| thread.pull_requests.iter())
            .filter(|pr| pr.is_open() && pr.checks_unverified)
        {
            if self.can_live_check_pr(pr) {
                github = true;
            } else {
                other = true;
            }
        }
        (github, other)
    }

    /// True when any indexed thread has an open PR whose check status could not
    /// be verified during the latest sync.
    pub fn has_unverified_pr_checks(&self) -> bool {
        let (github, other) = self.unverified_pr_breakdown();
        github || other
    }

    /// True when `(repository, number)` matches at least one indexed PR and
    /// every matching PR is explicitly hosted on `github.com`. Used to prevent
    /// `gh` fallback from querying `github.com` for GitHub Enterprise, GitLab,
    /// or unknown-host PRs when the MCP schema omits `host`.
    pub fn is_verified_github_pr(&self, repository: &str, number: u64) -> bool {
        let mut matched = false;
        for pr in self
            .threads
            .iter()
            .flat_map(|thread| thread.pull_requests.iter())
        {
            if pr.number == number
                && pr
                    .repository
                    .as_deref()
                    .is_some_and(|repo| repo.eq_ignore_ascii_case(repository))
            {
                matched = true;
                if !pr
                    .host
                    .as_deref()
                    .is_some_and(|host| host.trim().eq_ignore_ascii_case("github.com"))
                {
                    return false;
                }
            }
        }
        matched
    }

    /// Compact summary (max ~6 to 8 lines) for GPT-Live's silent
    /// startup `session.thinking.append`, with overall counts, snapshot
    /// freshness, an optional focus line, and the top 5 most urgent open
    /// threads. Returns an empty string when the index (and optional focus line)
    /// has nothing to report.
    pub fn format_live_briefing(
        &self,
        focus_projects: &[String],
        focus_line: Option<&str>,
        max_chars: usize,
    ) -> String {
        self.format_live_briefing_at(focus_projects, focus_line, max_chars, now_epoch_secs())
    }

    /// Deterministic version of [`Self::format_live_briefing`] parameterized by
    /// the current UNIX epoch timestamp (seconds) for freshness calculation.
    pub fn format_live_briefing_at(
        &self,
        focus_projects: &[String],
        focus_line: Option<&str>,
        max_chars: usize,
        now_secs: u64,
    ) -> String {
        self.format_live_briefing_for_context_at(
            focus_projects,
            focus_line,
            None,
            max_chars,
            now_secs,
        )
    }

    /// Like [`Self::format_live_briefing_at`], checking the precomputed priority
    /// digest against `expected_context` using the active locale.
    pub fn format_live_briefing_for_context_at(
        &self,
        focus_projects: &[String],
        focus_line: Option<&str>,
        expected_context: Option<&str>,
        max_chars: usize,
        now_secs: u64,
    ) -> String {
        self.format_live_briefing_for_locale_and_context_at(
            active_locale(),
            focus_projects,
            focus_line,
            expected_context,
            max_chars,
            now_secs,
        )
    }

    /// Locale-explicit version of [`Self::format_live_briefing_for_context_at`].
    pub fn format_live_briefing_for_locale_and_context_at(
        &self,
        locale: Locale,
        focus_projects: &[String],
        focus_line: Option<&str>,
        expected_context: Option<&str>,
        max_chars: usize,
        now_secs: u64,
    ) -> String {
        if max_chars == 0 {
            return String::new();
        }
        let clean_focus = focus_line.map(collapse_ws).filter(|line| !line.is_empty());

        if self.threads.is_empty() {
            return clean_focus
                .map(|focus| {
                    truncate_chars_and_weight(
                        &tf(locale, "briefing.focus_line", &[("focus", &focus)]),
                        max_chars,
                        LIVE_BRIEFING_MAX_WEIGHT,
                    )
                })
                .unwrap_or_default();
        }

        let total = self.threads.len();
        let mut urgent = 0usize;
        let mut waiting = 0usize;
        let mut blocked = 0usize;
        let mut review = 0usize;
        let mut running = 0usize;

        for thread in &self.threads {
            if card_urgency(thread) == Some(Urgency::High) {
                urgent += 1;
            }
            if is_running_status(&thread.status) {
                running += 1;
            }
            match priority_tier(thread, focus_projects) {
                PriorityTier::WaitingOnOwner => waiting += 1,
                PriorityTier::BlockedOrBroken => blocked += 1,
                PriorityTier::ReadyForReviewOrMerge => review += 1,
                PriorityTier::ActiveInFocusProject | PriorityTier::OtherOpen => {}
            }
        }

        let (age_label, stale) = snapshot_freshness(locale, self.synced_at_epoch_secs, now_secs);
        let unverified_prs = self.has_unverified_pr_checks();
        let status_note = match (stale, unverified_prs) {
            (true, true) => tf(
                locale,
                "briefing.status_stale_unverified",
                &[("age", &age_label)],
            ),
            (true, false) => tf(locale, "briefing.status_stale", &[("age", &age_label)]),
            (false, true) => tf(locale, "briefing.status_unverified", &[("age", &age_label)]),
            (false, false) => age_label,
        };
        let status_note = self.with_pin_count(status_note);
        let urgent_prefix = if urgent > 0 {
            let count = urgent.to_string();
            tf(locale, "briefing.urgent_prefix", &[("count", &count)])
        } else {
            String::new()
        };
        let total_s = total.to_string();
        let waiting_s = waiting.to_string();
        let blocked_s = blocked.to_string();
        let review_s = review.to_string();
        let running_s = running.to_string();
        let complete_digest = self
            .valid_priorities(focus_projects, expected_context)
            .filter(|digest| digest.complete && !stale && !unverified_prs);
        if let Some(digest) = complete_digest {
            let mut prefix_lines = Vec::with_capacity(4);
            prefix_lines.push(tf(
                locale,
                "briefing.priorities_header",
                &[
                    ("prefix", t(locale, "briefing.priorities_prefix")),
                    ("status", &status_note),
                    ("total", &total_s),
                    ("urgent", &urgent_prefix),
                    ("waiting", &waiting_s),
                    ("blocked", &blocked_s),
                    ("review", &review_s),
                ],
            ));
            prefix_lines.push(format_project_counts(locale, &digest.per_project));
            let candidates: Vec<&IndexedThread> = digest
                .close_candidates
                .iter()
                .filter_map(|id| self.threads.iter().find(|t| &t.thread_id == id))
                .collect();
            prefix_lines.push(format_close_candidates(locale, &candidates));
            if let Some(focus) = &clean_focus {
                let short_focus = truncate_chars_and_weight(focus, 40, 200);
                prefix_lines.push(tf(
                    locale,
                    "briefing.focus_line",
                    &[("focus", &short_focus)],
                ));
            }
            let top = &self.threads[..total.min(PRIORITY_TOP_N)];
            if let Some(text) = priority_rows(locale, prefix_lines.join("\n"), top, max_chars) {
                return text;
            }
        }

        let header = tf(
            locale,
            "briefing.overview_header",
            &[
                ("prefix", t(locale, "briefing.overview_prefix")),
                ("status", &status_note),
                ("total", &total_s),
                ("urgent", &urgent_prefix),
                ("waiting", &waiting_s),
                ("blocked", &blocked_s),
                ("review", &review_s),
                ("running", &running_s),
            ],
        );

        let mut prefix_lines = Vec::with_capacity(2);
        prefix_lines.push(header);
        if let Some(focus) = clean_focus {
            // Cap the focus line by both chars and weight so CJK focus text
            // never consumes half of the 500-token briefing budget.
            let short_focus = truncate_chars_and_weight(&focus, 60, 300);
            prefix_lines.push(tf(
                locale,
                "briefing.focus_line",
                &[("focus", &short_focus)],
            ));
        }

        let top_threads = self
            .sorted(focus_projects)
            .into_iter()
            .take(PRIORITY_TOP_N)
            .collect::<Vec<_>>();
        let prefix_chars: usize = prefix_lines
            .iter()
            .map(|line| line.chars().count())
            .sum::<usize>()
            + prefix_lines.len().saturating_sub(1);
        let prefix_weight: usize = prefix_lines
            .iter()
            .map(|line| briefing_weight(line))
            .sum::<usize>()
            + prefix_lines.len().saturating_sub(1) * 5;
        let natural_lines: Vec<String> = top_threads
            .iter()
            .map(|thread| {
                let tier = priority_tier(thread, focus_projects);
                let is_focus = is_focus_project(thread, focus_projects);
                format_briefing_thread_line(locale, thread, tier, is_focus, None)
            })
            .collect();
        let natural_chars: usize = prefix_chars
            + natural_lines
                .iter()
                .map(|line| 1 + line.chars().count())
                .sum::<usize>();
        let natural_weight: usize = prefix_weight
            + natural_lines
                .iter()
                .map(|line| briefing_char_weight('\n') + briefing_weight(line))
                .sum::<usize>();
        let thread_lines = if natural_chars <= max_chars
            && natural_weight <= LIVE_BRIEFING_MAX_WEIGHT
        {
            natural_lines
        } else {
            // Water-fill the available character and weight budgets so shorter
            // rows never waste budget needed by longer urgent rows.
            let mut rem_chars = max_chars.saturating_sub(prefix_chars + top_threads.len());
            let mut rem_weight =
                LIVE_BRIEFING_MAX_WEIGHT.saturating_sub(prefix_weight + top_threads.len() * 5);
            let mut fits_natural = vec![false; top_threads.len()];
            let mut rem_rows = top_threads.len();
            while rem_rows > 0 {
                let share_chars = rem_chars / rem_rows;
                let share_weight = rem_weight / rem_rows;
                let mut claimed_any = false;
                for (idx, line) in natural_lines.iter().enumerate() {
                    if fits_natural[idx] {
                        continue;
                    }
                    let line_chars = line.chars().count();
                    let line_weight = briefing_weight(line);
                    if line_chars <= share_chars && line_weight <= share_weight {
                        fits_natural[idx] = true;
                        rem_chars = rem_chars.saturating_sub(line_chars);
                        rem_weight = rem_weight.saturating_sub(line_weight);
                        rem_rows -= 1;
                        claimed_any = true;
                    }
                }
                if !claimed_any {
                    break;
                }
            }
            let has_multibyte_long = natural_lines
                .iter()
                .enumerate()
                .any(|(idx, line)| !fits_natural[idx] && is_wide_script(line));
            let min_readable_weight = if has_multibyte_long { 400 } else { 180 };
            let row_budget = (rem_rows > 0).then(|| {
                let per_row_chars = rem_chars / rem_rows;
                let per_row_weight = rem_weight / rem_rows;
                if per_row_chars >= 36 && per_row_weight >= min_readable_weight {
                    (per_row_chars, per_row_weight)
                } else {
                    // Even when all remaining rows cannot fit simultaneously,
                    // bound each row to a readable minimum so shown urgent
                    // rows keep a distinguishing title and action (with
                    // omitted-count footer for omitted rows).
                    let fallback_chars = per_row_chars.max(36).min(rem_chars);
                    let fallback_weight = per_row_weight.max(min_readable_weight).min(rem_weight);
                    (fallback_chars, fallback_weight)
                }
            });
            top_threads
                .into_iter()
                .zip(natural_lines)
                .enumerate()
                .map(|(idx, (thread, natural))| {
                    if fits_natural[idx] {
                        natural
                    } else {
                        let tier = priority_tier(thread, focus_projects);
                        let is_focus = is_focus_project(thread, focus_projects);
                        format_briefing_thread_line(locale, thread, tier, is_focus, row_budget)
                    }
                })
                .collect()
        };

        join_briefing_lines(
            locale,
            &prefix_lines,
            &thread_lines,
            max_chars,
            LIVE_BRIEFING_MAX_WEIGHT,
        )
    }

    /// Compact, deterministically prioritized view of open threads for Sol's
    /// local `t3_triage` tool, optionally filtered by project, tier, query, and
    /// limit. Includes snapshot freshness and stays well below `RESULT_LIMIT`
    /// (~20,000 chars).
    pub fn format_triage(&self, filter: &TriageFilter, focus_projects: &[String]) -> String {
        self.format_triage_for_locale_at(filter, focus_projects, now_epoch_secs(), active_locale())
    }

    /// Locale-explicit version of [`Self::format_triage`].
    pub fn format_triage_for_locale(
        &self,
        filter: &TriageFilter,
        focus_projects: &[String],
        locale: Locale,
    ) -> String {
        self.format_triage_for_locale_at(filter, focus_projects, now_epoch_secs(), locale)
    }

    /// Deterministic version of [`Self::format_triage`] parameterized by the
    /// current UNIX epoch timestamp (seconds) for freshness calculation.
    pub fn format_triage_at(
        &self,
        filter: &TriageFilter,
        focus_projects: &[String],
        now_secs: u64,
    ) -> String {
        self.format_triage_for_locale_at(filter, focus_projects, now_secs, active_locale())
    }

    /// Locale-explicit deterministic version of [`Self::format_triage_at`].
    pub fn format_triage_for_locale_at(
        &self,
        filter: &TriageFilter,
        focus_projects: &[String],
        now_secs: u64,
        locale: Locale,
    ) -> String {
        let focus_summary = {
            let clean: Vec<String> = focus_projects
                .iter()
                .map(|p| collapse_ws(p))
                .filter(|p| !p.is_empty())
                .take(8)
                .collect();
            if clean.is_empty() {
                t(locale, "triage.focus_none").to_owned()
            } else {
                let joined = truncate_chars(&clean.join(", "), 120);
                tf(locale, "triage.focus_some", &[("projects", &joined)])
            }
        };

        if self.threads.is_empty() {
            return if self.synced_at_epoch_secs.is_none() {
                tf(
                    locale,
                    "triage.empty_never_synced",
                    &[("focus_summary", &focus_summary)],
                )
            } else {
                let (age_label, stale) =
                    snapshot_freshness(locale, self.synced_at_epoch_secs, now_secs);
                if stale {
                    tf(
                        locale,
                        "triage.empty_stale",
                        &[("age", &age_label), ("focus_summary", &focus_summary)],
                    )
                } else {
                    tf(
                        locale,
                        "triage.empty_fresh",
                        &[("age", &age_label), ("focus_summary", &focus_summary)],
                    )
                }
            };
        }

        let sorted = self.sorted(focus_projects);
        let total = sorted.len();
        let mut urgent = 0usize;
        let mut waiting = 0usize;
        let mut blocked = 0usize;
        let mut review = 0usize;
        let mut focus_count = 0usize;
        let mut other_count = 0usize;

        for thread in &sorted {
            if card_urgency(thread) == Some(Urgency::High) {
                urgent += 1;
            }
            match priority_tier(thread, focus_projects) {
                PriorityTier::WaitingOnOwner => waiting += 1,
                PriorityTier::BlockedOrBroken => blocked += 1,
                PriorityTier::ReadyForReviewOrMerge => review += 1,
                PriorityTier::ActiveInFocusProject => focus_count += 1,
                PriorityTier::OtherOpen => other_count += 1,
            }
        }
        let urgent_prefix = if urgent > 0 {
            let count = urgent.to_string();
            tf(locale, "briefing.urgent_prefix", &[("count", &count)])
        } else {
            String::new()
        };

        let (age_label, stale) = snapshot_freshness(locale, self.synced_at_epoch_secs, now_secs);
        let (unverified_live, unverified_no_live) = self.unverified_pr_breakdown();
        let checks_unverified = t(locale, "triage.token.checks_unverified");
        let no_live_ci = t(locale, "triage.token.no_live_ci");
        let pr_note = match (unverified_live, unverified_no_live) {
            (true, true) => Some(tf(
                locale,
                "triage.pr_note_both",
                &[
                    ("checks_unverified", checks_unverified),
                    ("no_live_ci", no_live_ci),
                ],
            )),
            (true, false) => Some(tf(
                locale,
                "triage.pr_note_live",
                &[("checks_unverified", checks_unverified)],
            )),
            (false, true) => Some(tf(
                locale,
                "triage.pr_note_no_live",
                &[("no_live_ci", no_live_ci)],
            )),
            (false, false) => None,
        };
        let freshness = match (stale, pr_note.as_deref()) {
            (true, Some(pr_note)) => tf(
                locale,
                "triage.freshness_stale_pr",
                &[("age", &age_label), ("pr_note", pr_note)],
            ),
            (true, None) => tf(locale, "triage.freshness_stale", &[("age", &age_label)]),
            (false, Some(pr_note)) => tf(
                locale,
                "triage.freshness_fresh_pr",
                &[("age", &age_label), ("pr_note", pr_note)],
            ),
            (false, None) => tf(locale, "triage.freshness_fresh", &[("age", &age_label)]),
        };

        let freshness = self.with_pin_count(freshness);
        let project_filter = filter
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let query_filter = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_lowercase);

        let matched: Vec<(&IndexedThread, PriorityTier)> = sorted
            .into_iter()
            .map(|thread| (thread, priority_tier(thread, focus_projects)))
            .filter(|(thread, tier)| {
                if let Some(wanted_tier) = filter.tier
                    && *tier != wanted_tier
                {
                    return false;
                }
                if let Some(project) = project_filter
                    && !matches_project(thread, project)
                {
                    return false;
                }
                if let Some(query) = query_filter.as_deref()
                    && !matches_query(thread, query)
                {
                    return false;
                }
                true
            })
            .collect();

        let total_s = total.to_string();
        let waiting_s = waiting.to_string();
        let blocked_s = blocked.to_string();
        let review_s = review.to_string();
        let focus_s = focus_count.to_string();
        let other_s = other_count.to_string();

        let matched_total = matched.len();
        if matched_total == 0 {
            return tf(
                locale,
                "triage.no_matches",
                &[
                    ("freshness", &freshness),
                    ("total", &total_s),
                    ("urgent", &urgent_prefix),
                    ("waiting", &waiting_s),
                    ("blocked", &blocked_s),
                    ("review", &review_s),
                    ("focus", &focus_s),
                    ("other", &other_s),
                    ("focus_summary", &focus_summary),
                ],
            );
        }

        let limit = filter.limit.unwrap_or(matched_total);
        let candidates = &matched[..limit.min(matched_total)];
        let matched_s = matched_total.to_string();
        let max_shown_s = candidates.len().to_string();

        // Compute the exact worst-case header and truncation footer lengths so
        // the complete output always stays strictly within `TRIAGE_MAX_CHARS`.
        let max_header = tf(
            locale,
            "triage.header",
            &[
                ("freshness", &freshness),
                ("total", &total_s),
                ("urgent", &urgent_prefix),
                ("waiting", &waiting_s),
                ("blocked", &blocked_s),
                ("review", &review_s),
                ("focus", &focus_s),
                ("other", &other_s),
                ("focus_summary", &focus_summary),
                ("shown", &max_shown_s),
                ("matched", &matched_s),
            ],
        );
        let max_footer = tf(
            locale,
            "triage.omitted_footer",
            &[("omitted", &max_shown_s)],
        );
        let reserve = max_header.chars().count() + 1 + max_footer.chars().count();
        let body_budget = TRIAGE_MAX_CHARS.saturating_sub(reserve);
        let mut body_lines = Vec::with_capacity(candidates.len());
        let mut used_chars = 0usize;

        for (thread, tier) in candidates {
            let is_focus = is_focus_project(thread, focus_projects);
            let mut line = format_triage_thread_line(locale, self, thread, *tier, is_focus);
            if body_lines.is_empty() && line.chars().count() > body_budget {
                line = truncate_chars(&line, body_budget);
            }
            let cost = line.chars().count() + usize::from(!body_lines.is_empty());
            if !body_lines.is_empty() && used_chars + cost > body_budget {
                break;
            }
            used_chars += cost;
            body_lines.push(line);
        }

        let shown = body_lines.len();
        let shown_s = shown.to_string();
        let mut out = tf(
            locale,
            "triage.header",
            &[
                ("freshness", &freshness),
                ("total", &total_s),
                ("urgent", &urgent_prefix),
                ("waiting", &waiting_s),
                ("blocked", &blocked_s),
                ("review", &review_s),
                ("focus", &focus_s),
                ("other", &other_s),
                ("focus_summary", &focus_summary),
                ("shown", &shown_s),
                ("matched", &matched_s),
            ],
        );
        if !body_lines.is_empty() {
            out.push('\n');
            out.push_str(&body_lines.join("\n"));
        }
        if shown < candidates.len() {
            let omitted = (candidates.len() - shown).to_string();
            out.push_str(&tf(
                locale,
                "triage.omitted_footer",
                &[("omitted", &omitted)],
            ));
        }
        out
    }
}

/// Optional filters accepted by [`ThreadIndex::format_triage`] and the local
/// `t3_triage` tool.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TriageFilter {
    pub project_id: Option<String>,
    pub tier: Option<PriorityTier>,
    pub query: Option<String>,
    pub limit: Option<usize>,
}

impl PriorityTier {
    /// Parses a `t3_triage` category parameter (`waiting`, `blocked`, `review`,
    /// `focus`, `other`) into a [`PriorityTier`].
    pub fn parse_category(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "waiting" => Some(Self::WaitingOnOwner),
            "blocked" => Some(Self::BlockedOrBroken),
            "review" => Some(Self::ReadyForReviewOrMerge),
            "focus" => Some(Self::ActiveInFocusProject),
            "other" => Some(Self::OtherOpen),
            _ => None,
        }
    }

    /// Stable English category slug matching the `t3_triage` tool schema.
    pub fn category_slug(self) -> &'static str {
        match self {
            Self::WaitingOnOwner => "waiting",
            Self::BlockedOrBroken => "blocked",
            Self::ReadyForReviewOrMerge => "review",
            Self::ActiveInFocusProject => "focus",
            Self::OtherOpen => "other",
        }
    }

    /// Short Dutch label for spoken/briefing context.
    pub fn label_nl(self) -> &'static str {
        self.label_for(Locale::Nl)
    }

    /// Short localized label for spoken/briefing context.
    pub fn label_for(self, locale: Locale) -> &'static str {
        match self {
            Self::WaitingOnOwner => t(locale, "briefing.badge.waiting"),
            Self::BlockedOrBroken => t(locale, "briefing.badge.blocked"),
            Self::ReadyForReviewOrMerge => t(locale, "briefing.badge.review"),
            Self::ActiveInFocusProject => t(locale, "briefing.badge.focus"),
            Self::OtherOpen => t(locale, "briefing.badge.open"),
        }
    }
}

/// True for statuses where an agent is actively executing (excluding `waiting`,
/// which is paused waiting for user input).
fn is_running_status(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "preparing" | "queued" | "starting" | "running"
    )
}

fn snapshot_freshness(
    locale: Locale,
    synced_at_epoch_secs: Option<u64>,
    now_secs: u64,
) -> (String, bool) {
    let Some(synced_at) = synced_at_epoch_secs else {
        return (t(locale, "briefing.age.unknown").into(), true);
    };
    let age = now_secs.saturating_sub(synced_at);
    let stale = age > INDEX_STALE_AFTER_SECS;
    let label = if age < 60 {
        t(locale, "briefing.age.just_now").into()
    } else if age < 3600 {
        let count = (age / 60).to_string();
        tf(locale, "briefing.age.minutes", &[("count", &count)])
    } else if age < 86_400 {
        let count = (age / 3600).to_string();
        tf(locale, "briefing.age.hours", &[("count", &count)])
    } else {
        let count = (age / 86_400).to_string();
        tf(locale, "briefing.age.days", &[("count", &count)])
    };
    (label, stale)
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".into();
    }
    let head: String = text.chars().take(max_chars - 1).collect();
    let trimmed = match head.rfind(' ') {
        Some(pos) if pos >= head.len() / 2 => &head[..pos],
        _ => head.as_str(),
    };
    let clean = trimmed.trim_end_matches([',', ';', ':', '-', ' ']);
    if clean.is_empty() {
        format!("{}…", head.trim_end())
    } else {
        format!("{clean}…")
    }
}

/// Conservative single-append weight budget matching `t3voice_live::text`
/// (`APPEND_TOKEN_BUDGET * TOKEN_SCALE = 400 * 5 = 2000`, which guarantees
/// `<= 500` UTF-8 bytes and `<= 500` tokens under any byte-level BPE tokenizer).
const LIVE_BRIEFING_MAX_WEIGHT: usize = 400 * 5;

fn is_wide_script(text: &str) -> bool {
    text.chars().any(|c| c.len_utf8() >= 3 && c != '…')
}

fn briefing_char_weight(c: char) -> usize {
    if c.is_ascii_lowercase() {
        4
    } else if c.is_ascii() {
        5
    } else {
        c.len_utf8() * 5
    }
}

fn briefing_weight(text: &str) -> usize {
    text.chars().map(briefing_char_weight).sum()
}

fn truncate_chars_and_weight(text: &str, max_chars: usize, max_weight: usize) -> String {
    if max_chars == 0 || max_weight == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars && briefing_weight(text) <= max_weight {
        return text.to_owned();
    }
    let ellipsis_weight = briefing_char_weight('…');
    if max_chars == 1 || max_weight <= ellipsis_weight {
        let mut out = String::new();
        let mut used_weight = 0usize;
        for c in text.chars().take(max_chars) {
            let w = briefing_char_weight(c);
            if used_weight + w > max_weight {
                break;
            }
            out.push(c);
            used_weight += w;
        }
        return out;
    }
    let char_cap = max_chars - 1;
    let weight_cap = max_weight - ellipsis_weight;
    let mut head = String::new();
    let mut used_weight = 0usize;
    for c in text.chars().take(char_cap) {
        let w = briefing_char_weight(c);
        if used_weight + w > weight_cap {
            break;
        }
        head.push(c);
        used_weight += w;
    }
    let trimmed = match head.rfind(' ') {
        Some(pos) if pos >= head.len() / 2 => &head[..pos],
        _ => head.as_str(),
    };
    let clean = trimmed.trim_end_matches([',', ';', ':', '-', ' ']);
    if clean.is_empty() {
        format!("{}…", head.trim_end())
    } else {
        format!("{clean}…")
    }
}

fn join_briefing_lines(
    locale: Locale,
    prefix_lines: &[String],
    thread_lines: &[String],
    max_chars: usize,
    max_weight: usize,
) -> String {
    if prefix_lines.is_empty() || max_chars == 0 || max_weight == 0 {
        return String::new();
    }
    let newline_weight = briefing_char_weight('\n');
    let mut out = String::new();
    let mut out_chars = 0usize;
    let mut out_weight = 0usize;
    for (idx, line) in prefix_lines.iter().enumerate() {
        let line_chars = line.chars().count();
        let line_weight = briefing_weight(line);
        if idx == 0 {
            if line_chars <= max_chars && line_weight <= max_weight {
                out.push_str(line);
                out_chars = line_chars;
                out_weight = line_weight;
            } else {
                return truncate_chars_and_weight(line, max_chars, max_weight);
            }
            continue;
        }
        if out_chars + 1 + line_chars > max_chars
            || out_weight + newline_weight + line_weight > max_weight
        {
            return out;
        }
        out.push('\n');
        out.push_str(line);
        out_chars += 1 + line_chars;
        out_weight += newline_weight + line_weight;
    }

    let mut shown = 0usize;
    for (idx, line) in thread_lines.iter().enumerate() {
        let remaining_after = thread_lines.len().saturating_sub(idx + 1);
        let (footer_chars, footer_weight) = if remaining_after > 0 {
            let count_s = remaining_after.to_string();
            let footer = format!(
                "\n{}",
                tf(locale, "briefing.omitted_more", &[("count", &count_s)])
            );
            (footer.chars().count(), briefing_weight(&footer))
        } else {
            (0, 0)
        };
        let line_chars = line.chars().count();
        let line_weight = briefing_weight(line);
        if out_chars + 1 + line_chars + footer_chars > max_chars
            || out_weight + newline_weight + line_weight + footer_weight > max_weight
        {
            break;
        }
        out.push('\n');
        out.push_str(line);
        out_chars += 1 + line_chars;
        out_weight += newline_weight + line_weight;
        shown += 1;
    }

    // Never drop all rows when the #1 most urgent row can fit shortened alongside
    // the omission footer.
    if shown == 0
        && let Some(first) = thread_lines.first()
    {
        let remaining_after = thread_lines.len().saturating_sub(1);
        let (footer_chars, footer_weight) = if remaining_after > 0 {
            let count_s = remaining_after.to_string();
            let footer = format!(
                "\n{}",
                tf(locale, "briefing.omitted_more", &[("count", &count_s)])
            );
            (footer.chars().count(), briefing_weight(&footer))
        } else {
            (0, 0)
        };
        let avail_chars = max_chars.saturating_sub(out_chars + 1 + footer_chars);
        let avail_weight = max_weight.saturating_sub(out_weight + newline_weight + footer_weight);
        if avail_chars >= 12 && avail_weight >= 60 {
            let short = truncate_chars_and_weight(first, avail_chars, avail_weight);
            if !short.is_empty() {
                out.push('\n');
                out.push_str(&short);
                out_chars += 1 + short.chars().count();
                out_weight += newline_weight + briefing_weight(&short);
                shown = 1;
            }
        }
    }

    let omitted = thread_lines.len().saturating_sub(shown);
    if omitted > 0 {
        let count_s = omitted.to_string();
        let footer = tf(locale, "briefing.omitted_more", &[("count", &count_s)]);
        let footer_chars = footer.chars().count();
        let footer_weight = briefing_weight(&footer);
        if out_chars + 1 + footer_chars <= max_chars
            && out_weight + newline_weight + footer_weight <= max_weight
        {
            out.push('\n');
            out.push_str(&footer);
        }
    }
    out
}

// Reserve space for every title and reason before adding optional project
// labels. Never infer completeness from punctuation in user-provided text.
fn priority_rows(
    locale: Locale,
    mut text: String,
    top: &[IndexedThread],
    limit: usize,
) -> Option<String> {
    let mut names = HashSet::new();
    for (i, thread) in top.iter().enumerate() {
        let remaining = top.len() - i;
        let chars = (limit.checked_sub(text.chars().count())? / remaining).checked_sub(5)?;
        let weight = (LIVE_BRIEFING_MAX_WEIGHT.checked_sub(briefing_weight(&text))? / remaining)
            .checked_sub(25)?;
        let title = collapse_ws(&thread.title);
        let reason = collapse_ws(&fresh_card(thread)?.reason);
        let short = truncate_title_preserving_tail(&title, (chars / 2).min(32), weight / 2);
        if short.is_empty() || short.chars().count() < title.chars().count().min(7) {
            return None;
        }
        let qualified = format!(
            "{}/{}",
            short_project_name(&project_label_for(locale, thread)),
            short
        );
        let name = if qualified.chars().count() + reason.chars().count().min(18) <= chars
            && briefing_weight(&qualified) + briefing_weight(&reason).min(95) <= weight
        {
            qualified
        } else {
            short
        };
        let why = truncate_chars_and_weight(
            &reason,
            chars.checked_sub(name.chars().count())?,
            weight.checked_sub(briefing_weight(&name))?,
        );
        if why.is_empty()
            || why.chars().count() < reason.chars().count().min(8)
            || !names.insert(name.to_lowercase())
        {
            return None;
        }
        text.push_str(&format!("\n- {name}: {why}"));
    }
    Some(text)
}

fn short_project_name(name: &str) -> String {
    truncate_title_preserving_tail(&collapse_ws(name), 14, 80)
}

fn candidate_title(thread: &IndexedThread) -> String {
    truncate_title_preserving_tail(&collapse_ws(&thread.title), 18, 110)
}

/// Project counts line with at most three named projects so it stays short inside
/// the silent briefing.
fn format_project_counts(locale: Locale, counts: &[ProjectCount]) -> String {
    const NAMED: usize = 3;
    let mut parts: Vec<String> = counts
        .iter()
        .take(NAMED)
        .map(|entry| {
            let label = display_project_label(locale, &entry.project);
            format!("{} {}", short_project_name(&label), entry.count)
        })
        .collect();
    let rest: usize = counts.iter().skip(NAMED).map(|entry| entry.count).sum();
    let rest_projects = counts.len().saturating_sub(NAMED);
    if rest_projects > 0 {
        let projects_s = rest_projects.to_string();
        let count_s = rest.to_string();
        parts.push(tf(
            locale,
            "briefing.per_project_other",
            &[("projects", &projects_s), ("count", &count_s)],
        ));
    }
    let joined = parts.join(", ");
    tf(locale, "briefing.per_project", &[("parts", &joined)])
}

/// Advisory close-candidate line naming at most two short titles.
fn format_close_candidates(locale: Locale, candidates: &[&IndexedThread]) -> String {
    if candidates.is_empty() {
        return t(locale, "briefing.close_none").into();
    }
    let names: Vec<String> = candidates
        .iter()
        .take(2)
        .map(|thread| candidate_title(thread))
        .collect();
    let joined = names.join("; ");
    let more = candidates.len().saturating_sub(2);
    if more > 0 {
        let more_s = more.to_string();
        tf(
            locale,
            "briefing.close_more",
            &[("names", &joined), ("more", &more_s)],
        )
    } else {
        tf(locale, "briefing.close_some", &[("names", &joined)])
    }
}

fn format_pr_summary(locale: Locale, index: &ThreadIndex, prs: &[PullRequestInfo]) -> String {
    if prs.is_empty() {
        return String::new();
    }
    let checks_unverified = t(locale, "triage.token.checks_unverified");
    let no_live_ci = t(locale, "triage.token.no_live_ci");
    let mut ordered: Vec<&PullRequestInfo> = prs.iter().collect();
    ordered.sort_by_key(|pr| (!pr.has_failing_checks(), !pr.is_open(), pr.number));
    let parts: Vec<String> = ordered
        .into_iter()
        .take(2)
        .map(|pr| {
            let mut tags = Vec::new();
            if let Some(state) = pr.state.as_deref().filter(|s| !s.trim().is_empty()) {
                tags.push(truncate_chars(&collapse_ws(state), 16));
            }
            if pr.checks_unverified {
                if index.can_live_check_pr(pr) {
                    tags.push(checks_unverified.into());
                } else {
                    tags.push(format!("{checks_unverified}({no_live_ci})"));
                }
                if let Some(repo) = pr.repository.as_deref().filter(|r| !r.trim().is_empty()) {
                    // Preserve full repository paths (including deeply nested
                    // GitLab subgroups) so live lookups stay reusable; row-level
                    // budgeting in `format_triage_for_locale_at` still enforces `TRIAGE_MAX_CHARS`.
                    tags.push(format!("repo:{}", collapse_ws(repo)));
                }
                if let Some(host) = pr
                    .host
                    .as_deref()
                    .map(str::trim)
                    .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("github.com"))
                {
                    tags.push(format!("host:{}", truncate_chars(&collapse_ws(host), 253)));
                }
            } else if let Some(checks) = pr.checks.as_deref().filter(|s| !s.trim().is_empty()) {
                tags.push(format!(
                    "checks:{}",
                    truncate_chars(&collapse_ws(checks), 24)
                ));
            }
            if tags.is_empty() {
                format!("PR#{}", pr.number)
            } else {
                format!("PR#{}({})", pr.number, tags.join(","))
            }
        })
        .collect();
    parts.join(" ")
}

fn briefing_reason(thread: &IndexedThread, _tier: PriorityTier) -> Option<String> {
    let pick = |raw: Option<&str>| {
        raw.map(collapse_ws)
            .filter(|value| !value.is_empty())
            .map(|value| truncate_chars(&value, 38))
    };
    if let Some(card) = fresh_card(thread) {
        let preferred = pick(card.action_for_owner.as_deref())
            .or_else(|| pick(Some(card.reason.as_str())))
            .or_else(|| pick(Some(card.state.as_str())));
        if preferred.is_some() {
            return preferred;
        }
    }
    pick(thread.pending_question.as_deref())
        .or_else(|| pick(thread.last_message_snippet.as_deref()))
}

fn format_briefing_pr_meta(locale: Locale, prs: &[PullRequestInfo]) -> String {
    let mut ordered: Vec<&PullRequestInfo> = prs.iter().collect();
    ordered.sort_by_key(|pr| (!pr.has_failing_checks(), !pr.is_open(), pr.number));
    let Some(pr) = ordered.first() else {
        return String::new();
    };
    if pr.checks_unverified {
        let num = pr.number.to_string();
        tf(locale, "briefing.pr_unverified", &[("number", &num)])
    } else if pr.has_failing_checks() {
        format!("PR#{} failing", pr.number)
    } else if let Some(state) = pr
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("open"))
    {
        format!(
            "PR#{} {}",
            pr.number,
            truncate_chars(&collapse_ws(state), 12)
        )
    } else {
        format!("PR#{}", pr.number)
    }
}

fn format_briefing_badge(
    locale: Locale,
    thread: &IndexedThread,
    tier: PriorityTier,
    is_focus: bool,
) -> String {
    let urgency = card_urgency(thread);
    let primary = if urgency == Some(Urgency::High) && tier != PriorityTier::WaitingOnOwner {
        t(locale, "briefing.badge.urgent")
    } else {
        tier.label_for(locale)
    };
    let mut parts = vec![primary.to_owned()];
    if let Some(urgency) = urgency {
        parts.push(urgency.as_str().to_owned());
    }
    if is_focus && tier != PriorityTier::ActiveInFocusProject {
        parts.push(t(locale, "briefing.badge.focus").to_owned());
    }
    parts.join("|")
}

/// Truncates a title within `(max_chars, max_weight)` while keeping up to two
/// trailing characters after `…` when space permits, so long shared-prefix
/// titles (such as `緊急対応が必要な顧客案件確認1` / `...2`) stay distinct.
fn truncate_title_preserving_tail(text: &str, max_chars: usize, max_weight: usize) -> String {
    if max_chars == 0 || max_weight == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars && briefing_weight(text) <= max_weight {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let ellipsis_weight = briefing_char_weight('…');
    for tail_len in [2usize, 1] {
        if chars.len() <= tail_len + 2 || max_chars < tail_len + 3 {
            continue;
        }
        let tail: String = chars[chars.len() - tail_len..].iter().collect();
        let tail_weight = briefing_weight(&tail);
        if tail_weight + ellipsis_weight + 15 > max_weight {
            continue;
        }
        let head_char_cap = max_chars - tail_len - 1;
        let head_weight_cap = max_weight - tail_weight - ellipsis_weight;
        let mut head = String::new();
        let mut used_weight = 0usize;
        for &c in chars[..chars.len() - tail_len].iter().take(head_char_cap) {
            let w = briefing_char_weight(c);
            if used_weight + w > head_weight_cap {
                break;
            }
            head.push(c);
            used_weight += w;
        }
        let clean_head = head.trim_end_matches([',', ';', ':', '-', ' ']);
        if !clean_head.is_empty() {
            return format!("{clean_head}…{tail}");
        }
    }
    truncate_chars_and_weight(text, max_chars, max_weight)
}

fn format_briefing_thread_line(
    locale: Locale,
    thread: &IndexedThread,
    tier: PriorityTier,
    is_focus: bool,
    row_budget: Option<(usize, usize)>,
) -> String {
    let project = thread
        .project_name
        .as_deref()
        .or(thread.project_id.as_deref())
        .map(collapse_ws)
        .filter(|value| !value.is_empty())
        .map(|value| truncate_chars_and_weight(&value, 16, 95));
    let raw_title = {
        let clean = collapse_ws(&thread.title);
        if clean.is_empty() {
            t(locale, "briefing.untitled").into()
        } else {
            clean
        }
    };
    let title = truncate_title_preserving_tail(&raw_title, 28, 210);
    let name = match project.as_deref() {
        Some(project) => format!("{project}/{title}"),
        None => title.clone(),
    };
    let pr = format_briefing_pr_meta(locale, &thread.pull_requests);
    let status = truncate_chars(&collapse_ws(&thread.status), 16);
    let status_meta = if pr.is_empty() {
        if status.eq_ignore_ascii_case("completed")
            || (tier == PriorityTier::WaitingOnOwner && status.eq_ignore_ascii_case("waiting"))
        {
            String::new()
        } else {
            status
        }
    } else if status.is_empty() || status.eq_ignore_ascii_case("completed") {
        pr
    } else {
        format!("{status}, {pr}")
    };
    let badge = format_briefing_badge(locale, thread, tier, is_focus);
    let badge_prefix = format!("- [{badge}] ");
    let prefix_full = if status_meta.is_empty() {
        format!("{badge_prefix}{name}")
    } else {
        format!("{badge_prefix}{name} ({status_meta})")
    };
    let prefix_no_meta = format!("{badge_prefix}{name}");
    let prefix_title_only = format!("{badge_prefix}{title}");
    let fit_title_prefix = |max_c: usize, max_w: usize| {
        let bp_chars = badge_prefix.chars().count();
        let bp_weight = briefing_weight(&badge_prefix);
        if max_c > bp_chars + 3 && max_w > bp_weight + 30 {
            let short_title =
                truncate_title_preserving_tail(&raw_title, max_c - bp_chars, max_w - bp_weight);
            format!("{badge_prefix}{short_title}")
        } else {
            truncate_chars_and_weight(&prefix_title_only, max_c, max_w)
        }
    };
    let reason = briefing_reason(thread, tier);
    let Some((char_limit, weight_limit)) = row_budget else {
        return match reason {
            Some(reason) => format!("{prefix_full}: {reason}"),
            None => prefix_full,
        };
    };
    let Some(reason) = reason else {
        for candidate in [&prefix_full, &prefix_no_meta, &prefix_title_only] {
            if candidate.chars().count() <= char_limit && briefing_weight(candidate) <= weight_limit
            {
                return candidate.clone();
            }
        }
        return fit_title_prefix(char_limit, weight_limit);
    };
    let sep_weight = briefing_weight(": ");
    let wide_reason = is_wide_script(&reason);
    let min_reason_chars = if wide_reason { 6 } else { 12 };
    let min_reason_weight = if wide_reason { 95 } else { 56 };
    let reason_full_chars = reason.chars().count();
    let reason_full_weight = briefing_weight(&reason);
    let needed_reason_chars = min_reason_chars.min(reason_full_chars);
    let needed_reason_weight = min_reason_weight.min(reason_full_weight);
    let remaining_for = |cand: &str| {
        (
            char_limit.saturating_sub(cand.chars().count() + 2),
            weight_limit.saturating_sub(briefing_weight(cand) + sep_weight),
        )
    };
    let fits_reason =
        |rc: usize, rw: usize| rc >= needed_reason_chars && rw >= needed_reason_weight;

    // Shed lower-value metadata (`status_meta`, then shared `project/`) before
    // ever truncating `title`, so tight CJK or long focus rows keep
    // distinguishing titles and readable actions instead of collapsing to
    // identical prefixes.
    let mut chosen: Option<(String, usize, usize)> = None;
    for candidate in [&prefix_full, &prefix_no_meta, &prefix_title_only] {
        let (rc, rw) = remaining_for(candidate);
        if fits_reason(rc, rw) {
            chosen = Some((candidate.clone(), rc, rw));
            break;
        }
    }
    let (effective_prefix, reason_chars, reason_weight) = if let Some(found) = chosen {
        found
    } else if char_limit >= 32 && weight_limit >= needed_reason_weight + 110 {
        let target_prefix_chars = char_limit.saturating_sub(needed_reason_chars + 2);
        let target_prefix_weight = weight_limit.saturating_sub(needed_reason_weight + sep_weight);
        let shortened = fit_title_prefix(target_prefix_chars, target_prefix_weight);
        let (rc, rw) = remaining_for(&shortened);
        (shortened, rc, rw)
    } else if prefix_title_only.chars().count() <= char_limit
        && briefing_weight(&prefix_title_only) <= weight_limit
    {
        return prefix_title_only;
    } else {
        return fit_title_prefix(char_limit, weight_limit);
    };

    let reason_fits_in_full =
        reason_chars >= reason_full_chars && reason_weight >= reason_full_weight;
    if reason_fits_in_full || (reason_chars >= 6 && reason_weight >= 40) {
        let short_reason = truncate_chars_and_weight(&reason, reason_chars, reason_weight);
        if short_reason.is_empty() {
            effective_prefix
        } else {
            format!("{effective_prefix}: {short_reason}")
        }
    } else {
        effective_prefix
    }
}

fn format_triage_badge(
    locale: Locale,
    thread: &IndexedThread,
    tier: PriorityTier,
    is_focus: bool,
) -> String {
    let urgency = card_urgency(thread);
    let mut parts = Vec::with_capacity(4);
    if urgency == Some(Urgency::High) && tier != PriorityTier::WaitingOnOwner {
        parts.push(t(locale, "briefing.badge.urgent").into());
    }
    parts.push(format!("T{} {}", tier as u8, tier.category_slug()));
    if let Some(urgency) = urgency {
        parts.push(tf(
            locale,
            "triage.badge.urgency",
            &[("value", urgency.as_str())],
        ));
    }
    if is_focus {
        parts.push(t(locale, "triage.badge.focus_project").into());
    }
    parts.join(" | ")
}

fn format_triage_thread_line(
    locale: Locale,
    index: &ThreadIndex,
    thread: &IndexedThread,
    tier: PriorityTier,
    is_focus: bool,
) -> String {
    let project = thread
        .project_name
        .as_deref()
        .or(thread.project_id.as_deref())
        .map(collapse_ws)
        .filter(|value| !value.is_empty())
        .map(|value| truncate_chars(&value, 24))
        .unwrap_or_else(|| "-".into());
    let title = {
        let clean = collapse_ws(&thread.title);
        if clean.is_empty() {
            t(locale, "briefing.untitled").into()
        } else {
            truncate_chars(&clean, 44)
        }
    };
    let mut status_parts = vec![truncate_chars(&collapse_ws(&thread.status), 24)];
    if let Some(run_status) = thread.latest_run_status.as_deref().filter(|s| {
        s.eq_ignore_ascii_case("failed") && !thread.status.eq_ignore_ascii_case("failed")
    }) {
        status_parts.push(format!(
            "run={}",
            truncate_chars(&collapse_ws(run_status), 16)
        ));
    }
    let pr = format_pr_summary(locale, index, &thread.pull_requests);
    if !pr.is_empty() {
        status_parts.push(pr);
    }
    let status_text = status_parts.join(" ");

    let detail = if let Some(card) = fresh_card(thread) {
        let mut parts = Vec::new();
        let goal = collapse_ws(&card.goal);
        if !goal.is_empty() {
            let short = truncate_chars(&goal, 38);
            parts.push(tf(locale, "triage.field.goal", &[("value", &short)]));
        }
        let state = collapse_ws(&card.state);
        if !state.is_empty() {
            let short = truncate_chars(&state, 38);
            parts.push(tf(locale, "triage.field.state", &[("value", &short)]));
        }
        if let Some(action) = card
            .action_for_owner
            .as_deref()
            .map(collapse_ws)
            .filter(|value| !is_empty_action(value))
        {
            let short = truncate_chars(&action, 38);
            parts.push(tf(locale, "triage.field.action", &[("value", &short)]));
        }
        let reason = collapse_ws(&card.reason);
        if !reason.is_empty() {
            let short = truncate_chars(&reason, 38);
            parts.push(tf(locale, "triage.field.reason", &[("value", &short)]));
        }
        if parts.is_empty() {
            t(locale, "triage.no_summary").into()
        } else {
            parts.join("; ")
        }
    } else {
        let mut parts = Vec::new();
        if let Some(question) = thread
            .pending_question
            .as_deref()
            .map(collapse_ws)
            .filter(|value| !value.is_empty())
        {
            let short = truncate_chars(&question, 65);
            parts.push(tf(locale, "triage.field.question", &[("value", &short)]));
        }
        if let Some(snippet) = thread
            .last_message_snippet
            .as_deref()
            .map(collapse_ws)
            .filter(|value| !value.is_empty())
        {
            let cap = if parts.is_empty() { 95 } else { 65 };
            let short = truncate_chars(&snippet, cap);
            parts.push(tf(locale, "triage.field.message", &[("value", &short)]));
        }
        if parts.is_empty() {
            t(locale, "triage.no_summary").into()
        } else {
            parts.join("; ")
        }
    };

    let badge = format_triage_badge(locale, thread, tier, is_focus);
    format!(
        "- [{badge}] {project} | {title} | id={} | {status_text} | {detail}",
        thread.thread_id
    )
}

fn matches_project(thread: &IndexedThread, project: &str) -> bool {
    thread
        .project_id
        .as_deref()
        .is_some_and(|id| id.eq_ignore_ascii_case(project))
        || thread
            .project_name
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(project))
}

fn matches_query(thread: &IndexedThread, query_lower: &str) -> bool {
    let contains = |value: &str| value.to_lowercase().contains(query_lower);
    let contains_opt = |value: Option<&str>| value.is_some_and(contains);
    if contains(&thread.title)
        || contains(&thread.thread_id)
        || contains(&thread.status)
        || contains_opt(thread.project_name.as_deref())
        || contains_opt(thread.project_id.as_deref())
        || contains_opt(thread.pending_question.as_deref())
        || contains_opt(thread.last_message_snippet.as_deref())
    {
        return true;
    }
    if thread.has_fresh_card()
        && let Some(card) = thread.card.as_ref()
        && (contains(&card.goal)
            || contains(&card.state)
            || contains(&card.reason)
            || contains_opt(card.action_for_owner.as_deref()))
    {
        return true;
    }
    thread.pull_requests.iter().any(|pr| {
        contains(&format!("#{}", pr.number))
            || contains_opt(pr.repository.as_deref())
            || contains_opt(pr.state.as_deref())
            || contains_opt(pr.checks.as_deref())
    })
}

/// Fixed deterministic priority tiers for open threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PriorityTier {
    /// 1. Urgent (`card.urgency == High`) or waiting on the owner (`waitingForInput`,
    ///    `pending_question`, or `card.waiting_for_answer`) unless marked `Low`.
    WaitingOnOwner = 1,
    /// 2. Blocked or broken (failed run or verified failing PR checks).
    BlockedOrBroken = 2,
    /// 3. Ready for review/merge (finished thread with open PR or `ready_for_review_or_settle`),
    ///    or finished/focus thread with concrete non-low `action_for_owner`.
    ReadyForReviewOrMerge = 3,
    /// 4. Relevant open thread in a focus project (active, or finished with
    ///    non-low open stand/PR/action).
    ActiveInFocusProject = 4,
    /// 5. Other open threads (including fully handled low-urgency threads without action).
    OtherOpen = 5,
}

fn fresh_card(thread: &IndexedThread) -> Option<&Card> {
    if thread.has_fresh_card() {
        thread.card.as_ref()
    } else {
        None
    }
}

fn card_urgency(thread: &IndexedThread) -> Option<Urgency> {
    fresh_card(thread).map(|card| card.urgency)
}

/// Maps card urgency to a sortable rank: `High` (0) < `Medium` or unscored (1) < `Low` (2).
fn effective_urgency_rank(thread: &IndexedThread) -> u8 {
    match card_urgency(thread) {
        Some(Urgency::High) => 0,
        Some(Urgency::Medium) | None => 1,
        Some(Urgency::Low) => 2,
    }
}

fn has_live_input_request(thread: &IndexedThread) -> bool {
    thread.waiting_for_input
        || thread
            .pending_question
            .as_deref()
            .is_some_and(|q| !q.trim().is_empty())
}

fn has_action_for_owner(thread: &IndexedThread) -> bool {
    fresh_card(thread).is_some_and(|card| {
        card.action_for_owner
            .as_deref()
            .is_some_and(|action| !is_empty_action(action))
    })
}

fn is_finished_status(status: &str) -> bool {
    matches!(status.to_ascii_lowercase().as_str(), "completed" | "idle")
}

/// Fine-grained deterministic rank band driving [`sort_threads`].
/// High-urgency spoed threads always sort first alongside active input requests,
/// while [`priority_tier`] preserves honest operational categories for counts
/// and `t3_triage(category=...)` filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RankBand {
    /// 1. Urgent (`card.urgency == High`) or active `waiting_for_input`/`pending_question`
    ///    with `urgency != Low`.
    UrgentOrLiveInput = 1,
    /// 2. Card-reported `waiting_for_answer` (`urgency != Low`, without live input prompt).
    WaitingAnswerMedium = 2,
    /// 3. Blocked or broken business/focus/unscored run or PR checks.
    BlockedBusinessOrFocus = 3,
    /// 4. Ready for review/merge or open thread with concrete non-low `action_for_owner`.
    ReviewOrAction = 4,
    /// 5. Relevant open thread in a focus project (active, or finished with non-low open stand).
    FocusOpen = 5,
    /// 6. Other open threads (active non-focus, low questions, low non-focus hobby PRs/checks).
    OtherOpen = 6,
    /// 7. Fully handled finished `low`-urgency threads without open PR or `action_for_owner`.
    CompletedLowNoAction = 7,
}

/// True when a finished thread has no open PR, no live input request, is
/// explicitly marked low-urgency, and requires no action from the owner
/// (already handled, only unsettled).
fn is_low_done_without_action(thread: &IndexedThread) -> bool {
    is_finished_status(&thread.status)
        && !thread.has_open_pr()
        && !has_live_input_request(thread)
        && !fresh_card(thread).is_some_and(|card| card.waiting_for_answer)
        && card_urgency(thread) == Some(Urgency::Low)
        && !has_action_for_owner(thread)
}

/// Operational check for `category="waiting"` / `PriorityTier::WaitingOnOwner`.
/// Keeps every real input request or unanswered question visible regardless of
/// `Urgency`, while [`rank_band`] keeps `Low`-urgency waiting items ranked
/// below urgent and focus work.
fn is_waiting_category(thread: &IndexedThread) -> bool {
    has_live_input_request(thread) || fresh_card(thread).is_some_and(|card| card.waiting_for_answer)
}

fn rank_band(thread: &IndexedThread, focus_projects: &[String]) -> RankBand {
    let urgency = card_urgency(thread);
    let is_focus = is_focus_project(thread, focus_projects);
    let has_action = has_action_for_owner(thread);

    // Completed low-urgency threads without open PR, live input prompt, or
    // action sink straight to the bottom even if an older run failed or the
    // project is a focus project.
    if is_low_done_without_action(thread) {
        return RankBand::CompletedLowNoAction;
    }
    // Any remaining thread explicitly scored `Urgency::Low` (hobby, private,
    // or non-urgent even in a focus project or with an open/failing PR) stays
    // in `OtherOpen` so it can never outrank `Medium` or `High` business/focus
    // work; secondary sort still orders focus and actions first inside the band.
    if urgency == Some(Urgency::Low) {
        return RankBand::OtherOpen;
    }
    if urgency == Some(Urgency::High) || has_live_input_request(thread) {
        return RankBand::UrgentOrLiveInput;
    }
    if fresh_card(thread).is_some_and(|card| card.waiting_for_answer) {
        return RankBand::WaitingAnswerMedium;
    }
    if is_blocked_or_broken(thread) {
        return RankBand::BlockedBusinessOrFocus;
    }
    if is_ready_for_review_or_merge(thread, has_action) {
        return RankBand::ReviewOrAction;
    }
    if is_focus
        && (is_active_status(&thread.status)
            || thread.has_open_pr()
            || has_action
            || urgency == Some(Urgency::Medium))
    {
        return RankBand::FocusOpen;
    }
    RankBand::OtherOpen
}

impl RankBand {
    /// The `reason.code` T3 Core uses for the same band in `GET /v1/overview`.
    fn core_code(self) -> &'static str {
        match self {
            Self::UrgentOrLiveInput => "urgent-or-waiting-for-input",
            Self::WaitingAnswerMedium => "waiting-for-answer",
            Self::BlockedBusinessOrFocus => "blocked",
            Self::ReviewOrAction => "review-or-action",
            Self::FocusOpen => "focus-open",
            Self::OtherOpen => "open",
            Self::CompletedLowNoAction => "done-no-action",
        }
    }
}

/// The rank band that orders `thread`, named with T3 Core's `reason.code`
/// (for the shadow comparison with Core; ids and codes only).
pub fn priority_band_code(thread: &IndexedThread, focus_projects: &[String]) -> &'static str {
    rank_band(thread, focus_projects).core_code()
}

/// Classifies an indexed thread into one of the five operational categories used
/// by header counts and `t3_triage(category=...)` filters. High-urgency spoed
/// threads without an open question keep their real operational category (e.g.
/// `BlockedOrBroken`, `ReadyForReviewOrMerge`, `ActiveInFocusProject`, or
/// `OtherOpen`) instead of being mislabelled as waiting on a question, while
/// still sorting first via [`sort_threads`].
pub fn priority_tier(thread: &IndexedThread, focus_projects: &[String]) -> PriorityTier {
    let urgency = card_urgency(thread);
    let is_focus = is_focus_project(thread, focus_projects);
    let has_action = has_action_for_owner(thread);

    if is_low_done_without_action(thread) {
        return PriorityTier::OtherOpen;
    }
    if is_waiting_category(thread) {
        return PriorityTier::WaitingOnOwner;
    }
    if is_blocked_or_broken(thread) {
        return PriorityTier::BlockedOrBroken;
    }
    if is_review_category(thread) {
        return PriorityTier::ReadyForReviewOrMerge;
    }
    if is_focus
        && (is_active_status(&thread.status)
            || thread.has_open_pr()
            || has_action
            || urgency == Some(Urgency::Medium)
            || urgency == Some(Urgency::High))
    {
        return PriorityTier::ActiveInFocusProject;
    }
    PriorityTier::OtherOpen
}

/// Sorts threads deterministically by priority band, card urgency
/// (`High` > `Medium`/unscored > `Low`), `is_focus_project` (`true` > `false`),
/// `has_action_for_owner` (`true` > `false`), `updated_at` newest first, and
/// `thread_id` ascending.
pub fn sort_threads(threads: &mut [IndexedThread], focus_projects: &[String]) {
    threads.sort_by(|a, b| compare_threads(a, b, focus_projects));
}

fn thread_sort_key<'a>(
    thread: &'a IndexedThread,
    focus_projects: &[String],
) -> (
    RankBand,
    u8,
    bool,
    bool,
    std::cmp::Reverse<&'a str>,
    &'a str,
) {
    let band = rank_band(thread, focus_projects);
    let urgency_rank = effective_urgency_rank(thread);
    let not_focus = !is_focus_project(thread, focus_projects);
    let no_action = !has_action_for_owner(thread);
    (
        band,
        urgency_rank,
        not_focus,
        no_action,
        std::cmp::Reverse(thread.updated_at.as_str()),
        thread.thread_id.as_str(),
    )
}

fn compare_threads(
    a: &IndexedThread,
    b: &IndexedThread,
    focus_projects: &[String],
) -> std::cmp::Ordering {
    thread_sort_key(a, focus_projects).cmp(&thread_sort_key(b, focus_projects))
}

fn is_blocked_or_broken(thread: &IndexedThread) -> bool {
    thread.status.eq_ignore_ascii_case("failed")
        || thread
            .latest_run_status
            .as_deref()
            .is_some_and(|status| status.eq_ignore_ascii_case("failed"))
        || thread.has_failing_pr_checks()
}

/// Operational check for `category="review"` / `PriorityTier::ReadyForReviewOrMerge`.
/// Matches only threads that are genuinely ready to review, merge, or settle
/// (a finished thread with an open PR, or an explicit `ready_for_review_or_settle`
/// card flag even while an agent continues running), never unrelated non-review
/// actions like payments or visa paperwork.
fn is_review_category(thread: &IndexedThread) -> bool {
    if is_low_done_without_action(thread) {
        return false;
    }
    (is_finished_status(&thread.status) && thread.has_open_pr())
        || fresh_card(thread).is_some_and(|card| card.ready_for_review_or_settle)
}

fn is_ready_for_review_or_merge(thread: &IndexedThread, has_action: bool) -> bool {
    let finished = is_finished_status(&thread.status);
    // Called only for non-`Low` threads: finished open PRs, explicit review/merge
    // readiness (finished or running), or any concrete `action_for_owner` rank
    // ahead of background focus work and hobby items.
    (finished && thread.has_open_pr())
        || fresh_card(thread).is_some_and(|card| card.ready_for_review_or_settle)
        || has_action
}

/// True for statuses where an agent run is actively in progress.
fn is_active_status(status: &str) -> bool {
    matches!(
        status.to_ascii_lowercase().as_str(),
        "preparing" | "queued" | "starting" | "running" | "waiting"
    )
}

/// Display name of a thread's project for cached per-project counts.
fn project_label(thread: &IndexedThread) -> String {
    thread
        .project_name
        .as_deref()
        .or(thread.project_id.as_deref())
        .map(collapse_ws)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| NO_PROJECT_SENTINEL.into())
}

const NO_PROJECT_SENTINEL: &str = "zonder project";

fn project_label_for(locale: Locale, thread: &IndexedThread) -> String {
    display_project_label(locale, &project_label(thread))
}

fn display_project_label(locale: Locale, stored: &str) -> String {
    if stored.is_empty() || stored == NO_PROJECT_SENTINEL {
        t(locale, "briefing.no_project").into()
    } else {
        stored.into()
    }
}

/// Conservative, advisory-only settle candidate: read at its latest revision,
/// a fresh card for the current context that marks it `Low` with nothing left
/// to do, finished without open PR, question, failure, or focus project.
fn is_close_candidate(
    thread: &IndexedThread,
    focus_projects: &[String],
    expected_context: Option<&str>,
) -> bool {
    thread.has_fresh_read()
        && thread.has_fresh_card_for_context(expected_context)
        && is_low_done_without_action(thread)
        && !thread
            .card
            .as_ref()
            .is_some_and(|card| card.ready_for_review_or_settle)
        && !is_blocked_or_broken(thread)
        && !is_focus_project(thread, focus_projects)
}

fn is_focus_project(thread: &IndexedThread, focus_projects: &[String]) -> bool {
    focus_projects.iter().any(|focus| {
        let focus = focus.trim();
        if focus.is_empty() {
            return false;
        }
        thread
            .project_id
            .as_deref()
            .is_some_and(|id| id.eq_ignore_ascii_case(focus))
            || thread
                .project_name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(focus))
    })
}

/// Removes credentials and collapses whitespace/control characters so no secret
/// can ever land in `thread-index.json`.
pub fn sanitize_cached_text(text: &str) -> String {
    redact_text(text)
}

/// Sanitizes an optional excerpt: omits it completely if it contains
/// credentials, otherwise returns the sanitized non-empty text.
pub fn sanitize_excerpt(text: Option<String>) -> Option<String> {
    text.and_then(|raw| {
        if contains_credential(&raw) {
            None
        } else {
            let clean = sanitize_cached_text(&raw);
            (!clean.is_empty()).then_some(clean)
        }
    })
}

/// Sanitizes every user-visible field of a card and normalizes empty / "none"
/// actions to `None`.
pub fn sanitize_card(mut card: Card) -> Card {
    card.goal = sanitize_cached_text(&card.goal);
    card.state = sanitize_cached_text(&card.state);
    card.reason = sanitize_cached_text(&card.reason);
    card.action_for_owner = card
        .action_for_owner
        .map(|action| sanitize_cached_text(&action))
        .filter(|action| !is_empty_action(action));
    card
}

fn is_empty_action(action: &str) -> bool {
    let trimmed = action.trim().trim_end_matches(['.', '。']);
    trimmed.is_empty()
        || matches!(
            trimmed.to_lowercase().as_str(),
            "geen"
                | "geen actie"
                | "geen actie nodig"
                | "geen actie vereist"
                | "geen antwoord nodig"
                | "niets"
                | "niets nodig"
                | "none"
                | "no action"
                | "no action needed"
                | "nothing"
                | "keine"
                | "keine aktion"
                | "ninguna"
                | "aucune"
                | "brak"
                | "ingen"
                | "nenhuma"
                | "нет"
                | "なし"
                | "없음"
                | "无"
                | "n/a"
                | "n.v.t"
                | "-"
        )
}

fn sanitize_prs(prs: Vec<PullRequestInfo>) -> Vec<PullRequestInfo> {
    prs.into_iter()
        .map(|mut pr| {
            pr.repository = pr
                .repository
                .map(|repo| sanitize_cached_text(&repo))
                .filter(|repo| !repo.is_empty());
            pr.host = pr
                .host
                .map(|host| sanitize_cached_text(&host))
                .filter(|host| !host.is_empty());
            pr
        })
        .collect()
}

// --------------------------------------------------------------- persistence

/// Why the cache file gave no index.
enum CacheReadError {
    Missing,
    Unreadable(std::io::Error),
    Version(u32),
    Corrupt(serde_json::Error),
}

/// Persistent JSON cache with atomic writes and safe recovery.
#[derive(Clone, Debug)]
pub struct IndexStore {
    path: PathBuf,
}

impl IndexStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Resolves `T3VOICE_THREAD_INDEX_PATH`, falling back to
    /// `~/Library/Application Support/T3 Voice/thread-index.json`.
    pub fn from_env() -> Option<Self> {
        if let Some(override_path) = std::env::var_os(CACHE_ENV).filter(|v| !v.is_empty()) {
            return Some(Self::new(PathBuf::from(override_path)));
        }
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
        Some(Self::new(PathBuf::from(home).join(DEFAULT_RELATIVE_PATH)))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads the cached index, returning an empty index when missing, corrupt,
    /// or written with an incompatible schema version.
    pub fn load(&self) -> ThreadIndex {
        match self.read() {
            Ok(index) => index,
            Err(CacheReadError::Missing) => ThreadIndex::default(),
            Err(CacheReadError::Unreadable(error)) => {
                logln!("thread-index lezen mislukt ({error}); start met lege cache");
                ThreadIndex::default()
            }
            Err(CacheReadError::Version(version)) => {
                logln!(
                    "thread-index versie {} niet ondersteund (verwacht {}); start met lege cache",
                    version,
                    CACHE_VERSION
                );
                ThreadIndex::default()
            }
            Err(CacheReadError::Corrupt(error)) => {
                logln!("thread-index is corrupt ({error}); start met lege cache");
                ThreadIndex::default()
            }
        }
    }

    /// The cached index only when it was read and parsed at the current
    /// schema version; `None` (without logging) when missing, unreadable,
    /// corrupt or incompatible, so a caller can tell "no snapshot" from an
    /// empty one.
    pub fn load_snapshot(&self) -> Option<ThreadIndex> {
        self.read().ok()
    }

    fn read(&self) -> std::result::Result<ThreadIndex, CacheReadError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(CacheReadError::Missing);
            }
            Err(error) => return Err(CacheReadError::Unreadable(error)),
        };
        match serde_json::from_slice::<ThreadIndex>(&bytes) {
            Ok(index) if index.version == CACHE_VERSION => Ok(index),
            Ok(index) => Err(CacheReadError::Version(index.version)),
            Err(error) => Err(CacheReadError::Corrupt(error)),
        }
    }

    /// Atomically writes `index` to disk via a sibling temporary file + rename.
    pub fn save(&self, index: &ThreadIndex) -> Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|error| Error::Other(format!("cache-map maken mislukt: {error}")))?;
        }
        let payload = serde_json::to_vec_pretty(index)
            .map_err(|error| Error::Other(format!("thread-index serialiseren mislukt: {error}")))?;
        let tmp_path = temp_path_for(&self.path);

        let write_result = (|| -> std::io::Result<()> {
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp_path)?;
            file.write_all(&payload)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &self.path)?;
            Ok(())
        })();

        if let Err(error) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(Error::Other(format!(
                "thread-index opslaan mislukt: {error}"
            )));
        }
        Ok(())
    }
}

fn temp_path_for(path: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("thread-index.json");
    path.with_file_name(format!(".{name}.tmp.{pid}.{seq}"))
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// -------------------------------------------------------- incremental sync

/// One open thread entry returned by `t3_thread_list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedThread {
    pub pinned: Option<bool>,
    pub thread_id: String,
    pub project_id: Option<String>,
    pub title: String,
    pub status: String,
    pub updated_at: String,
    pub waiting_for_input: bool,
    /// `Some(vec![])` means the server explicitly reported no linked PRs
    /// (clearing any previously cached PRs). `None` means PR metadata was omitted.
    pub pull_requests: Option<Vec<PullRequestInfo>>,
}

/// Compact read result for a single new or changed thread (`view: "messages"`,
/// `limit: 2`, `maxCharsPerItem: 400`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadSnippet {
    pub status: Option<String>,
    pub updated_at: Option<String>,
    pub waiting_for_input: bool,
    pub pending_question: Option<String>,
    pub latest_run_status: Option<String>,
    pub pull_requests: Option<Vec<PullRequestInfo>>,
    pub last_message_snippet: Option<String>,
}

/// Read-only data source used to synchronize the local thread index.
#[async_trait]
pub trait IndexSource: Send + Sync {
    async fn projects(&self) -> Result<Vec<ProjectRef>>;
    async fn open_threads(&self) -> Result<Vec<ListedThread>>;
    async fn read_thread_snippet(&self, thread_id: &str, max_chars: usize)
    -> Result<ThreadSnippet>;
    /// Reads live state and CI check status for one linked pull request.
    async fn read_pr_status(
        &self,
        host: Option<&str>,
        repository: &str,
        number: u64,
    ) -> Result<PullRequestStatus>;
}

/// Outcome metrics of one incremental sync pass (Option A stage).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub total: usize,
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub read_errors: usize,
    pub pr_checks_refreshed: usize,
}

/// Outcome metrics of one background card summarization pass (Option B stage).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SummaryStats {
    pub attempted: usize,
    pub succeeded: usize,
    pub failed: usize,
}

fn merge_pr_list(
    incoming: Option<Vec<PullRequestInfo>>,
    previous: Option<&[PullRequestInfo]>,
) -> Vec<PullRequestInfo> {
    let Some(incoming) = incoming else {
        return previous
            .map(<[PullRequestInfo]>::to_vec)
            .unwrap_or_default();
    };
    let prev_checks: HashMap<_, _> = previous
        .into_iter()
        .flatten()
        .map(|pr| {
            (
                (pr.repository.as_deref(), pr.number),
                (pr.checks.clone(), pr.checks_unverified),
            )
        })
        .collect();

    sanitize_prs(incoming)
        .into_iter()
        .map(|mut pr| {
            if pr.checks.is_none()
                && let Some((cached, unverified)) =
                    prev_checks.get(&(pr.repository.as_deref(), pr.number))
            {
                pr.checks = cached.clone();
                pr.checks_unverified = *unverified;
            }
            pr
        })
        .collect()
}

/// Synchronizes `existing` against `source` using an incremental diff on
/// `updated_at`, then refreshes live PR check state independently of thread
/// `updated_at` so CI transitions re-rank threads immediately.
pub async fn sync_open_threads(
    existing: &ThreadIndex,
    source: Arc<dyn IndexSource>,
    focus_projects: &[String],
    max_read_concurrency: usize,
) -> Result<(ThreadIndex, SyncStats)> {
    let listed = source.open_threads().await?;
    let project_names: HashMap<String, String> = match source.projects().await {
        Ok(projects) => projects
            .into_iter()
            .map(|p| (p.id, sanitize_cached_text(&p.name)))
            .collect(),
        Err(error) => {
            logln!("thread-index: projectnamen ophalen overgeslagen ({error})");
            HashMap::new()
        }
    };

    let mut previous: HashMap<&str, &IndexedThread> = existing
        .threads
        .iter()
        .map(|t| (t.thread_id.as_str(), t))
        .collect();

    let mut stats = SyncStats::default();
    let mut threads = Vec::with_capacity(listed.len());
    let mut to_read: Vec<(ListedThread, Option<IndexedThread>, Option<String>, bool)> = Vec::new();

    for item in listed {
        let prev = previous.remove(item.thread_id.as_str());
        let project_name = item
            .project_id
            .as_deref()
            .and_then(|id| project_names.get(id).cloned())
            .or_else(|| {
                prev.and_then(|p| p.project_name.as_deref())
                    .map(sanitize_cached_text)
            })
            .filter(|name| !name.is_empty());

        let same_updated = prev.is_some_and(|p| p.updated_at == item.updated_at);
        let already_read = prev
            .is_some_and(|p| p.last_read_updated_at.as_deref() == Some(item.updated_at.as_str()));
        let needs_question =
            item.waiting_for_input && prev.is_none_or(|p| p.pending_question.is_none());

        if let Some(prev) = prev
            && same_updated
            && already_read
            && !needs_question
        {
            stats.unchanged += 1;
            let pull_requests = merge_pr_list(item.pull_requests, Some(&prev.pull_requests));
            threads.push(IndexedThread {
                pinned: item.pinned,
                thread_id: item.thread_id,
                project_id: item.project_id,
                project_name,
                title: sanitize_cached_text(&item.title),
                status: item.status,
                updated_at: item.updated_at,
                last_read_updated_at: prev.last_read_updated_at.clone(),
                waiting_for_input: item.waiting_for_input,
                pending_question: if item.waiting_for_input {
                    sanitize_excerpt(prev.pending_question.clone())
                } else {
                    None
                },
                latest_run_status: prev.latest_run_status.clone(),
                pull_requests,
                last_message_snippet: sanitize_excerpt(prev.last_message_snippet.clone()),
                card: prev.card.clone().map(sanitize_card),
            });
        } else {
            if prev.is_some() {
                stats.updated += 1;
            } else {
                stats.added += 1;
            }
            to_read.push((item, prev.cloned(), project_name, same_updated));
        }
    }

    stats.removed = previous.len();

    let semaphore = Arc::new(Semaphore::new(max_read_concurrency.max(1)));
    let mut join_set = JoinSet::new();

    for (item, prev, project_name, same_updated) in to_read {
        let permit_pool = semaphore.clone();
        let source = source.clone();

        join_set.spawn(async move {
            let _permit = permit_pool.acquire_owned().await.ok();
            let result = source
                .read_thread_snippet(&item.thread_id, MAX_SNIPPET_CHARS)
                .await;
            (item, prev, project_name, same_updated, result)
        });
    }

    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((item, prev, project_name, same_updated, Ok(snippet))) => {
                let updated_at = snippet
                    .updated_at
                    .filter(|s| !s.is_empty())
                    .unwrap_or(item.updated_at);
                let status = snippet
                    .status
                    .filter(|s| !s.is_empty())
                    .unwrap_or(item.status);
                let waiting_for_input = item.waiting_for_input || snippet.waiting_for_input;
                let prev_prs = prev.as_ref().map(|p| p.pull_requests.as_slice());
                let pull_requests =
                    merge_pr_list(snippet.pull_requests.or(item.pull_requests), prev_prs);
                let candidate_card = if same_updated {
                    prev.and_then(|p| p.card).map(sanitize_card)
                } else {
                    None
                };
                let mut thread = IndexedThread {
                    pinned: item.pinned,
                    thread_id: item.thread_id,
                    project_id: item.project_id,
                    project_name,
                    title: sanitize_cached_text(&item.title),
                    status,
                    last_read_updated_at: Some(updated_at.clone()),
                    updated_at,
                    waiting_for_input,
                    pending_question: sanitize_excerpt(snippet.pending_question),
                    latest_run_status: snippet.latest_run_status,
                    pull_requests,
                    last_message_snippet: sanitize_excerpt(snippet.last_message_snippet),
                    card: candidate_card,
                };
                // Drop any preserved card whose summary inputs changed (e.g.
                // after a retried read now supplies a snippet or question).
                if !thread.has_fresh_card() {
                    thread.card = None;
                }
                threads.push(thread);
            }
            Ok((item, prev, project_name, same_updated, Err(error))) => {
                stats.read_errors += 1;
                logln!(
                    "thread-index: lezen van {} mislukt: {error}",
                    item.thread_id
                );
                let prev_prs = prev.as_ref().map(|p| p.pull_requests.as_slice());
                let pull_requests = merge_pr_list(item.pull_requests, prev_prs);
                let (
                    last_read_updated_at,
                    last_message_snippet,
                    pending_question,
                    latest_run_status,
                    card,
                ) = if let Some(prev) = prev {
                    if same_updated {
                        (
                            prev.last_read_updated_at,
                            sanitize_excerpt(prev.last_message_snippet),
                            sanitize_excerpt(prev.pending_question),
                            prev.latest_run_status,
                            prev.card.map(sanitize_card),
                        )
                    } else {
                        // Keep the old `last_read_updated_at` so the next sync
                        // retries reading the new `updated_at`.
                        (prev.last_read_updated_at, None, None, None, None)
                    }
                } else {
                    (None, None, None, None, None)
                };
                threads.push(IndexedThread {
                    pinned: item.pinned,
                    thread_id: item.thread_id,
                    project_id: item.project_id,
                    project_name,
                    title: sanitize_cached_text(&item.title),
                    status: item.status,
                    updated_at: item.updated_at,
                    last_read_updated_at,
                    waiting_for_input: item.waiting_for_input,
                    pending_question,
                    latest_run_status,
                    pull_requests,
                    last_message_snippet,
                    card,
                });
            }
            Err(join_error) => {
                stats.read_errors += 1;
                logln!("thread-index: leestaak afgebroken: {join_error}");
            }
        }
    }

    // Refresh live PR state & check status for all open PRs independently of
    // thread `updated_at` so CI failures immediately re-rank a thread.
    stats.pr_checks_refreshed =
        refresh_open_pr_statuses(&mut threads, source, max_read_concurrency).await;

    // Expire any card whose summary inputs changed (such as PR state/checks or
    // status transitions on an unchanged timestamp).
    for thread in &mut threads {
        if !thread.has_fresh_card() {
            thread.card = None;
        }
    }

    sort_threads(&mut threads, focus_projects);
    stats.total = threads.len();

    let next = ThreadIndex {
        version: CACHE_VERSION,
        priorities: None,
        synced_at_epoch_secs: Some(now_epoch_secs()),
        threads,
    };
    Ok((next, stats))
}

async fn refresh_open_pr_statuses(
    threads: &mut [IndexedThread],
    source: Arc<dyn IndexSource>,
    max_concurrency: usize,
) -> usize {
    let mut unique_prs: HashSet<(Option<String>, String, u64)> = HashSet::new();
    for thread in threads.iter() {
        for pr in &thread.pull_requests {
            if pr.is_open()
                && let Some(repo) = pr.repository.as_deref().filter(|r| !r.is_empty())
            {
                unique_prs.insert((pr.host.clone(), repo.to_owned(), pr.number));
            }
        }
    }
    let mut statuses: HashMap<(Option<String>, String, u64), PullRequestStatus> = HashMap::new();
    if !unique_prs.is_empty() {
        let semaphore = Arc::new(Semaphore::new(max_concurrency.max(1)));
        let mut join_set = JoinSet::new();
        for (host, repo, number) in unique_prs {
            let permit_pool = semaphore.clone();
            let source = source.clone();
            join_set.spawn(async move {
                let _permit = permit_pool.acquire_owned().await.ok();
                let status = source.read_pr_status(host.as_deref(), &repo, number).await;
                (host, repo, number, status)
            });
        }

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok((host, repo, number, Ok(status))) => {
                    statuses.insert((host, repo, number), status);
                }
                Ok((_, repo, number, Err(error))) => {
                    logln!("thread-index: PR-status {repo}#{number} ophalen mislukt: {error}");
                }
                Err(join_error) => {
                    logln!("thread-index: PR-statustaak afgebroken: {join_error}");
                }
            }
        }
    }

    let refreshed = statuses.len();
    for thread in threads.iter_mut() {
        for pr in &mut thread.pull_requests {
            if !pr.is_open() {
                continue;
            }
            if let Some(repo) = pr.repository.as_deref().filter(|r| !r.is_empty())
                && let Some(status) = statuses.get(&(pr.host.clone(), repo.to_owned(), pr.number))
            {
                if let Some(state) = &status.state {
                    pr.state = Some(state.clone());
                }
                pr.checks = status.checks.clone();
                pr.checks_unverified =
                    status.checks_incomplete && status.checks.as_deref() != Some("failing");
            } else {
                // Live PR check refresh failed or lacked a repository; never
                // present cached checks as verified under a fresh sync timestamp.
                pr.checks_unverified = true;
            }
        }
    }
    refreshed
}

/// Runs `summarize` concurrently (bounded by `max_concurrency`) for every
/// thread in `candidates` that has a fresh read and does not yet have a fresh
/// [`Card`], returning the generated cards keyed by `thread_id`.
pub async fn collect_stale_cards<F, Fut>(
    candidates: &[IndexedThread],
    max_concurrency: usize,
    summarize: F,
) -> (HashMap<String, Card>, SummaryStats)
where
    F: Fn(IndexedThread) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Card>> + Send + 'static,
{
    collect_stale_cards_for_context(candidates, None, max_concurrency, summarize).await
}

/// Like [`collect_stale_cards`], but also treats cards whose
/// [`Card::summarized_context`] does not match `expected_context` as stale and
/// stamps newly generated cards with `expected_context`.
pub async fn collect_stale_cards_for_context<F, Fut>(
    candidates: &[IndexedThread],
    expected_context: Option<&str>,
    max_concurrency: usize,
    summarize: F,
) -> (HashMap<String, Card>, SummaryStats)
where
    F: Fn(IndexedThread) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Card>> + Send + 'static,
{
    let summarize = Arc::new(summarize);
    let (cards, stats, _) = collect_stale_cards_for_context_pausable(
        candidates,
        expected_context,
        max_concurrency,
        None,
        move |thread| {
            let summarize = summarize.clone();
            async move { summarize(thread).await.map(Some) }
        },
    )
    .await;
    (cards, stats)
}

/// Like [`collect_stale_cards_for_context`], but checks `paused` before every
/// card request (after acquiring a concurrency permit and computing the
/// fingerprint). Returning `Ok(None)` from `summarize` also marks the pass
/// paused (for example when a lower layer detected `paused` immediately before
/// HTTP `.send()`), without recording an error. Already completed cards are
/// returned normally alongside `was_paused == true`.
pub async fn collect_stale_cards_for_context_pausable<F, Fut>(
    candidates: &[IndexedThread],
    expected_context: Option<&str>,
    max_concurrency: usize,
    paused: Option<Arc<AtomicBool>>,
    summarize: F,
) -> (HashMap<String, Card>, SummaryStats, bool)
where
    F: Fn(IndexedThread) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<Card>>> + Send + 'static,
{
    let pending: Vec<IndexedThread> = candidates
        .iter()
        .filter(|thread| {
            thread.has_fresh_read() && !thread.has_fresh_card_for_context(expected_context)
        })
        .cloned()
        .collect();

    if pending.is_empty() {
        return (HashMap::new(), SummaryStats::default(), false);
    }
    if paused
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
    {
        return (HashMap::new(), SummaryStats::default(), true);
    }

    let summarize = Arc::new(summarize);
    let semaphore = Arc::new(Semaphore::new(max_concurrency.max(1)));
    let mut join_set = JoinSet::new();

    for thread in pending {
        let permit_pool = semaphore.clone();
        let summarize = summarize.clone();
        let pause_flag = paused.clone();
        join_set.spawn(async move {
            let _permit = permit_pool.acquire_owned().await.ok();
            let thread_id = thread.thread_id.clone();
            let updated_at = thread.updated_at.clone();
            let fingerprint = thread.summary_fingerprint();
            if pause_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::SeqCst))
            {
                return None;
            }
            match summarize(thread).await {
                Ok(None) => None,
                Ok(Some(card)) => Some((thread_id, updated_at, fingerprint, Ok(card))),
                Err(error) => Some((thread_id, updated_at, fingerprint, Err(error))),
            }
        });
    }

    let mut stats = SummaryStats::default();
    let mut cards: HashMap<String, Card> = HashMap::new();
    let mut was_paused = false;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(None) => {
                was_paused = true;
            }
            Ok(Some((thread_id, updated_at, fingerprint, Ok(mut card)))) => {
                stats.attempted += 1;
                card.summarized_updated_at = updated_at;
                card.summarized_fingerprint = Some(fingerprint);
                if let Some(ctx) = expected_context {
                    card.summarized_context = Some(ctx.to_owned());
                }
                cards.insert(thread_id, sanitize_card(card));
                stats.succeeded += 1;
            }
            Ok(Some((thread_id, _, _, Err(error)))) => {
                stats.attempted += 1;
                logln!("thread-index: samenvatten van {thread_id} mislukt: {error}");
                stats.failed += 1;
            }
            Err(join_error) => {
                stats.attempted += 1;
                logln!("thread-index: samenvattaak afgebroken: {join_error}");
                stats.failed += 1;
            }
        }
    }

    (cards, stats, was_paused)
}

/// Convenience helper that collects stale cards and applies them in place.
pub async fn summarize_stale_cards<F, Fut>(
    index: &mut ThreadIndex,
    focus_projects: &[String],
    max_concurrency: usize,
    summarize: F,
) -> SummaryStats
where
    F: Fn(IndexedThread) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Card>> + Send + 'static,
{
    let (cards, stats) = collect_stale_cards(&index.threads, max_concurrency, summarize).await;
    if !cards.is_empty() {
        index.apply_cards(cards, focus_projects);
    }
    stats
}

#[cfg(test)]
mod pulse_fixtures;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    #[test]
    fn pins_require_complete_metadata_and_count_only_pinned_threads() {
        let mut index = ThreadIndex::default();
        index.threads.push(sample_thread("a", "1"));
        index.threads.push(sample_thread("b", "1"));
        index.threads[0].pinned = Some(true);
        assert_eq!(index.with_pin_count("fresh".into()), "fresh");
        index.threads[1].pinned = Some(false);
        index.synced_at_epoch_secs = Some(100);
        assert!(
            index
                .format_live_briefing_at(&[], None, 1500, 101)
                .contains("pinnedOpenLocal=1")
        );
        assert!(
            index
                .format_triage_at(&TriageFilter::default(), &[], 101)
                .contains("pinnedOpenLocal=1")
        );
        assert_eq!(
            index.with_pin_count("fresh".into()),
            "fresh; pinnedOpenLocal=1"
        );
        index.threads[0].pinned = Some(false);
        assert_eq!(
            index.with_pin_count("fresh".into()),
            "fresh; pinnedOpenLocal=0"
        );
    }

    fn sample_thread(id: &str, updated_at: &str) -> IndexedThread {
        IndexedThread {
            pinned: None,
            thread_id: id.into(),
            project_id: Some("proj-other".into()),
            project_name: Some("Other".into()),
            title: format!("Thread {id}"),
            status: "running".into(),
            updated_at: updated_at.into(),
            last_read_updated_at: Some(updated_at.into()),
            waiting_for_input: false,
            pending_question: None,
            latest_run_status: None,
            pull_requests: Vec::new(),
            last_message_snippet: Some(format!("Laatste bericht van {id}")),
            card: None,
        }
    }

    fn sample_card(
        updated_at: &str,
        action: Option<&str>,
        state: &str,
        waiting_for_answer: bool,
        ready_for_review_or_settle: bool,
    ) -> Card {
        Card {
            goal: "Doel".into(),
            state: state.into(),
            action_for_owner: action.map(str::to_owned),
            waiting_for_answer,
            ready_for_review_or_settle,
            urgency: Urgency::Medium,
            reason: "Reden".into(),
            summarized_updated_at: updated_at.into(),
            summarized_fingerprint: None,
            summarized_context: None,
            language: None,
        }
    }

    fn attach_fresh_card(
        thread: &mut IndexedThread,
        action: Option<&str>,
        state: &str,
        waiting_for_answer: bool,
        ready_for_review_or_settle: bool,
    ) {
        attach_fresh_card_with_urgency(
            thread,
            action,
            state,
            waiting_for_answer,
            ready_for_review_or_settle,
            Urgency::Medium,
        );
    }

    fn attach_fresh_card_with_urgency(
        thread: &mut IndexedThread,
        action: Option<&str>,
        state: &str,
        waiting_for_answer: bool,
        ready_for_review_or_settle: bool,
        urgency: Urgency,
    ) {
        let fp = thread.summary_fingerprint();
        let mut card = sample_card(
            &thread.updated_at,
            action,
            state,
            waiting_for_answer,
            ready_for_review_or_settle,
        );
        card.urgency = urgency;
        card.summarized_fingerprint = Some(fp);
        thread.card = Some(card);
    }

    fn temp_store(label: &str) -> (PathBuf, IndexStore) {
        let dir = std::env::temp_dir().join(format!(
            "t3voice-index-test-{}-{}-{label}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("thread-index.json");
        (dir, IndexStore::new(path))
    }

    fn index_with_action(action: &str) -> ThreadIndex {
        let mut thread = sample_thread("legacy-card", "2026-12-17T10:00:00Z");
        attach_fresh_card(
            &mut thread,
            Some(action),
            "Synthetische status",
            false,
            false,
        );
        ThreadIndex {
            threads: vec![thread],
            ..ThreadIndex::default()
        }
    }

    #[test]
    fn an_index_round_trips_its_cards_under_the_neutral_action_field() {
        let (dir, store) = temp_store("neutral-action");
        let current = index_with_action("Review de open PR");
        store.save(&current).unwrap();

        let loaded = store.load();
        assert_eq!(loaded, current, "no card, fingerprint or context is lost");
        let written = fs::read_to_string(&store.path).unwrap();
        assert!(written.contains("\"action_for_owner\": \"Review de open PR\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn another_action_field_is_never_read_as_the_action_nor_written_back() {
        let (dir, store) = temp_store("other-action");
        let current = index_with_action("Nieuwe actie");
        let other = serde_json::to_string(&current).unwrap().replace(
            "\"action_for_owner\":\"Nieuwe actie\"",
            "\"action_for_example\":\"Oude actie\"",
        );
        assert!(other.contains("Oude actie"));
        let parsed: ThreadIndex = serde_json::from_str(&other).unwrap();
        assert_eq!(parsed, index_with_action_none(&current));

        store.save(&parsed).unwrap();
        let rewritten = fs::read_to_string(&store.path).unwrap();
        assert!(!rewritten.contains("action_for_example"));
        assert!(!rewritten.contains("Oude actie"));
        let _ = fs::remove_dir_all(&dir);
    }

    fn index_with_action_none(index: &ThreadIndex) -> ThreadIndex {
        let mut without = index.clone();
        for thread in &mut without.threads {
            if let Some(card) = thread.card.as_mut() {
                card.action_for_owner = None;
            }
        }
        without
    }

    #[test]
    fn priority_rules_order_all_five_tiers_deterministically() {
        let focus = vec!["T3 Voice".to_string(), "proj-focus-id".to_string()];

        let mut t1_flag = sample_thread("t1-flag", "2026-12-17T10:00:00Z");
        t1_flag.waiting_for_input = true;

        let mut t1_question = sample_thread("t1-question", "2026-12-17T11:00:00Z");
        t1_question.pending_question = Some("Welke kleur?".into());

        let mut t1_card = sample_thread("t1-card", "2026-12-17T09:00:00Z");
        attach_fresh_card(
            &mut t1_card,
            Some("Beantwoord de vraag over caching"),
            "Wacht op keuze",
            true,
            false,
        );

        let mut t2_failed = sample_thread("t2-failed", "2026-12-17T12:00:00Z");
        t2_failed.status = "failed".into();

        let mut t2_run = sample_thread("t2-run", "2026-12-17T10:30:00Z");
        t2_run.latest_run_status = Some("failed".into());

        let mut t2_pr_checks = sample_thread("t2-checks", "2026-12-17T13:00:00Z");
        t2_pr_checks.status = "completed".into();
        t2_pr_checks.pull_requests.push(PullRequestInfo {
            number: 42,
            state: Some("open".into()),
            checks: Some("failing".into()),
            checks_unverified: false,
            repository: Some("alex/t3-voice".into()),
            host: Some("github.com".into()),
        });

        let mut t3_pr = sample_thread("t3-pr", "2026-12-17T14:00:00Z");
        t3_pr.status = "completed".into();
        t3_pr.pull_requests.push(PullRequestInfo {
            number: 18,
            state: Some("open".into()),
            checks: Some("passing".into()),
            checks_unverified: false,
            repository: Some("alex/t3-voice".into()),
            host: Some("github.com".into()),
        });

        let mut t3_settle = sample_thread("t3-settle", "2026-12-17T15:00:00Z");
        t3_settle.status = "completed".into();
        attach_fresh_card(
            &mut t3_settle,
            Some("Review en settle deze thread"),
            "Klaar om te settlen",
            false,
            true,
        );

        let mut t4_name = sample_thread("t4-name", "2026-12-17T16:00:00Z");
        t4_name.status = "running".into();
        t4_name.project_name = Some("t3 voice".into());

        let mut t4_id = sample_thread("t4-id", "2026-12-17T15:30:00Z");
        t4_id.status = "queued".into();
        t4_id.project_id = Some("proj-focus-id".into());

        let t5_old = sample_thread("t5-old", "2026-12-17T08:00:00Z");
        let t5_new = sample_thread("t5-new", "2026-12-17T17:00:00Z");

        let mut threads = vec![
            t5_old,
            t4_id,
            t3_pr,
            t2_run,
            t1_card,
            t5_new,
            t4_name,
            t3_settle,
            t2_pr_checks,
            t1_flag,
            t2_failed,
            t1_question,
        ];
        sort_threads(&mut threads, &focus);

        let order: Vec<&str> = threads.iter().map(|t| t.thread_id.as_str()).collect();
        assert_eq!(
            order,
            vec![
                "t1-question",
                "t1-flag",
                "t1-card",
                "t2-checks",
                "t2-failed",
                "t2-run",
                "t3-settle",
                "t3-pr",
                "t4-name",
                "t4-id",
                "t5-new",
                "t5-old",
            ]
        );
    }

    #[test]
    fn negative_priority_cases_never_misclassify_negated_text_or_idle_focus_threads() {
        let focus = vec!["T3 Voice".to_string()];

        let mut negated = sample_thread("negated", "2026-12-17T10:00:00Z");
        negated.status = "idle".into();
        attach_fresh_card(
            &mut negated,
            Some("Geen antwoord nodig"),
            "Nog niet klaar voor review",
            false,
            false,
        );
        assert_eq!(priority_tier(&negated, &focus), PriorityTier::OtherOpen);

        let mut idle_focus = sample_thread("idle-focus", "2026-12-17T11:00:00Z");
        idle_focus.status = "idle".into();
        idle_focus.project_name = Some("T3 Voice".into());
        assert_eq!(priority_tier(&idle_focus, &focus), PriorityTier::OtherOpen);

        let mut completed_focus = sample_thread("done-focus", "2026-12-17T12:00:00Z");
        completed_focus.status = "completed".into();
        completed_focus.project_name = Some("T3 Voice".into());
        assert_eq!(
            priority_tier(&completed_focus, &focus),
            PriorityTier::OtherOpen
        );

        // Even with `ready_for_review_or_settle = true`, a completed low-urgency
        // thread without an open PR and without `action_for_owner` sinks to OtherOpen.
        let mut low_done = sample_thread("low-done", "2026-12-17T13:00:00Z");
        low_done.status = "completed".into();
        low_done.project_name = Some("T3 Voice".into());
        attach_fresh_card_with_urgency(
            &mut low_done,
            None,
            "Volledig afgehandeld",
            false,
            true,
            Urgency::Low,
        );
        assert_eq!(priority_tier(&low_done, &focus), PriorityTier::OtherOpen);
    }

    #[test]
    fn realistic_31_thread_regression_ranks_urgency_focus_and_action_cleanly() {
        let focus = vec![
            "QRT".to_string(),
            "Sparrow".to_string(),
            "tidewater".to_string(),
            "Bluebird Northwind".to_string(),
        ];

        // Real edge case #28: Syncasso/KvK verstreken betaaltermijn (completed, no waiting_for_answer).
        let mut syncasso = sample_thread("t-28-syncasso", "2026-12-16T09:00:00Z");
        syncasso.project_name = Some("Administratie".into());
        syncasso.title = "Syncasso/KvK verstreken betaaltermijn".into();
        syncasso.status = "completed".into();
        attach_fresh_card_with_urgency(
            &mut syncasso,
            Some("Betaal of reageer vandaag op aanmaning"),
            "Betaaltermijn is verstreken",
            false,
            false,
            Urgency::High,
        );

        // Real edge case #29: URGENT VANDAAG Juralink / paspoort & visum (completed, no waiting_for_answer).
        let mut juralink = sample_thread("t-29-juralink", "2026-12-17T08:00:00Z");
        juralink.project_name = Some("Juridisch".into());
        juralink.title = "URGENT VANDAAG Juralink paspoort & visum".into();
        juralink.status = "completed".into();
        attach_fresh_card_with_urgency(
            &mut juralink,
            Some("Stuur paspoort- en visumstukken vandaag"),
            "Deadline vandaag bij Juralink",
            false,
            false,
            Urgency::High,
        );

        // Medium active waiting question in focus project (below High spoed, above card-only medium wait).
        let mut qrt_live_wait = sample_thread("t-qrt-wait", "2026-12-17T10:00:00Z");
        qrt_live_wait.project_name = Some("QRT".into());
        qrt_live_wait.title = "Retourflow vereenvoudigen".into();
        qrt_live_wait.status = "waiting".into();
        qrt_live_wait.waiting_for_input = true;
        qrt_live_wait.pending_question = Some("Welke marge aanhouden op de marktplaats?".into());
        attach_fresh_card_with_urgency(
            &mut qrt_live_wait,
            Some("Kies marktplaatsmarge"),
            "Wacht op keuze",
            true,
            false,
            Urgency::Medium,
        );

        // Card-only medium waiting_for_answer (non-focus, below active live wait).
        let mut client_card_wait = sample_thread("t-client-wait", "2026-12-17T16:00:00Z");
        client_card_wait.project_name = Some("Klantwerk".into());
        client_card_wait.title = "Offerte goedkeuren".into();
        client_card_wait.status = "completed".into();
        attach_fresh_card_with_urgency(
            &mut client_card_wait,
            Some("Keur de offerte goed"),
            "Wacht op akkoord",
            true,
            false,
            Urgency::Medium,
        );

        // Broken focus-project PR must rank before broken hobby prototype PR.
        let mut tidewater_broken = sample_thread("t-tidewater-broken", "2026-12-17T07:00:00Z");
        tidewater_broken.project_name = Some("tidewater".into());
        tidewater_broken.title = "Pilot checkout fix".into();
        tidewater_broken.status = "completed".into();
        tidewater_broken.pull_requests.push(PullRequestInfo {
            number: 55,
            state: Some("open".into()),
            checks: Some("failing".into()),
            checks_unverified: false,
            repository: Some("alex/tidewater".into()),
            host: Some("github.com".into()),
        });
        attach_fresh_card_with_urgency(
            &mut tidewater_broken,
            Some("Herstel falende test in PR 55"),
            "CI faalt op tidewater pilot",
            false,
            false,
            Urgency::Medium,
        );

        // Real edge case: hobby prototype with failing PR checks (Antique Photo Restoration, low)
        // — even when the summarizer suggests checking CI, it must stay below medium focus work.
        let mut antique_broken = sample_thread("t-antique", "2026-12-17T17:00:00Z");
        antique_broken.project_name = Some("Hobby".into());
        antique_broken.title = "Antique Photo Restoration".into();
        antique_broken.status = "completed".into();
        antique_broken.pull_requests.push(PullRequestInfo {
            number: 3,
            state: Some("open".into()),
            checks: Some("failing".into()),
            checks_unverified: false,
            repository: Some("alex/archive-site".into()),
            host: Some("github.com".into()),
        });
        attach_fresh_card_with_urgency(
            &mut antique_broken,
            Some("Bekijk de falende check"),
            "Prototype met falende checks",
            false,
            false,
            Urgency::Low,
        );

        // Running client thread with medium urgency and concrete action_for_owner
        // must rank ahead of background focus work and hobby items, without being
        // misclassified as `category="review"`.
        let mut running_client_action = sample_thread("t-client-running", "2026-12-16T11:00:00Z");
        running_client_action.project_name = Some("Klantwerk".into());
        running_client_action.title = "Landingpage lancering".into();
        running_client_action.status = "running".into();
        attach_fresh_card_with_urgency(
            &mut running_client_action,
            Some("Keur het ontwerp goed"),
            "Agent wacht op ontwerpkeuze naast bouw",
            false,
            false,
            Urgency::Medium,
        );

        // Running client thread with open PR and explicit `ready_for_review_or_settle`
        // (even without a separate `action_for_owner`) must rank in `ReviewOrAction`
        // AND appear in `category="review"`.
        let mut running_client_pr_ready =
            sample_thread("t-client-pr-ready", "2026-12-16T10:30:00Z");
        running_client_pr_ready.project_name = Some("Klantwerk".into());
        running_client_pr_ready.title = "Checkout PR klaar voor review".into();
        running_client_pr_ready.status = "running".into();
        running_client_pr_ready.pull_requests.push(PullRequestInfo {
            number: 17,
            state: Some("open".into()),
            checks: Some("passing".into()),
            checks_unverified: false,
            repository: Some("alex/client".into()),
            host: Some("github.com".into()),
        });
        attach_fresh_card_with_urgency(
            &mut running_client_pr_ready,
            None,
            "PR klaar voor review terwijl agent documentatie bijwerkt",
            false,
            true,
            Urgency::Medium,
        );

        // Completed focus-project thread with concrete action/PR (Tier 3) beats non-focus experiment.
        let mut tidewater_action = sample_thread("t-tidewater-action", "2026-12-16T12:00:00Z");
        tidewater_action.project_name = Some("tidewater".into());
        tidewater_action.title = "Pilot prijsbesluit".into();
        tidewater_action.status = "completed".into();
        attach_fresh_card_with_urgency(
            &mut tidewater_action,
            Some("Hak de knoop door over pilot-pricing"),
            "Analyse klaar voor besluit",
            false,
            true,
            Urgency::Medium,
        );

        // Completed focus-project thread with open stand (medium, no action/PR) lands in Tier 4 (focus)!
        let mut bluebird_open_stand = sample_thread("t-bluebird-stand", "2026-12-16T10:00:00Z");
        bluebird_open_stand.project_name = Some("Bluebird Northwind".into());
        bluebird_open_stand.title = "Printpartner koppelen".into();
        bluebird_open_stand.status = "completed".into();
        attach_fresh_card_with_urgency(
            &mut bluebird_open_stand,
            None,
            "Basis staat, vervolgstap gepland",
            false,
            false,
            Urgency::Medium,
        );

        // Non-focus low-urgency experiment with an open PR (Tier 3 bottom, behind tidewater focus action).
        let mut experiment_pr = sample_thread("t-exp-pr", "2026-12-17T18:00:00Z");
        experiment_pr.project_name = Some("Playground".into());
        experiment_pr.title = "Clipart experiment".into();
        experiment_pr.status = "completed".into();
        experiment_pr.pull_requests.push(PullRequestInfo {
            number: 9,
            state: Some("open".into()),
            checks: Some("passing".into()),
            checks_unverified: false,
            repository: Some("alex/asset-library".into()),
            host: Some("github.com".into()),
        });
        attach_fresh_card_with_urgency(
            &mut experiment_pr,
            None,
            "Speelproject PR",
            false,
            false,
            Urgency::Low,
        );

        // Real edge case: low privé-vraag (waiting_for_input = true, urgency = Low) must NOT jump to Tier 1!
        let mut low_private_q = sample_thread("t-private-low", "2026-12-17T19:00:00Z");
        low_private_q.project_name = Some("Privé".into());
        low_private_q.title = "Privévraag over fotoalbum".into();
        low_private_q.status = "waiting".into();
        low_private_q.waiting_for_input = true;
        low_private_q.pending_question = Some("Welke omslagkleur?".into());
        attach_fresh_card_with_urgency(
            &mut low_private_q,
            Some("Kies een kleur wanneer het uitkomt"),
            "Niet-urgente privévraag",
            true,
            false,
            Urgency::Low,
        );

        // Real edge case: REWE boodschappen (completed, low, no action, no PR) sinks to bottom.
        let mut rewe_done = sample_thread("t-rewe", "2026-12-17T20:00:00Z");
        rewe_done.project_name = Some("Privé".into());
        rewe_done.title = "REWE boodschappen".into();
        rewe_done.status = "completed".into();
        attach_fresh_card_with_urgency(
            &mut rewe_done,
            None,
            "Boodschappenlijst is al afgerond",
            false,
            true,
            Urgency::Low,
        );

        // Real edge case: 3D golf hobby (completed, low, no action, no PR) sinks to bottom.
        let mut golf_done = sample_thread("t-3d-golf", "2026-12-17T19:30:00Z");
        golf_done.project_name = Some("Games".into());
        golf_done.title = "3D golf prototype".into();
        golf_done.status = "completed".into();
        attach_fresh_card_with_urgency(
            &mut golf_done,
            None,
            "Speelproject afgerond",
            false,
            false,
            Urgency::Low,
        );

        let mut threads = vec![
            golf_done,
            rewe_done,
            low_private_q,
            experiment_pr,
            bluebird_open_stand,
            running_client_pr_ready,
            running_client_action,
            tidewater_action,
            antique_broken,
            tidewater_broken,
            client_card_wait,
            qrt_live_wait,
            syncasso,
            juralink,
        ];
        sort_threads(&mut threads, &focus);

        let pos = |id: &str| {
            threads
                .iter()
                .position(|t| t.thread_id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
        };

        // 1. Both High spoed items rank at the very top (above low private Q, hobby failing PR, REWE).
        assert_eq!(threads[0].thread_id, "t-29-juralink");
        assert_eq!(threads[1].thread_id, "t-28-syncasso");
        assert!(pos("t-28-syncasso") < pos("t-private-low"));
        assert!(pos("t-28-syncasso") < pos("t-antique"));
        assert!(pos("t-28-syncasso") < pos("t-rewe"));

        // 2. Active medium wait comes before card-only medium waiting_for_answer.
        assert!(pos("t-qrt-wait") < pos("t-client-wait"));

        // 3. Within Tier 2, business/focus failing PR beats hobby failing PR; and
        //    the low-urgency non-focus hobby failing PR drops below medium focus work!
        assert!(pos("t-tidewater-broken") < pos("t-antique"));
        assert!(pos("t-tidewater-action") < pos("t-antique"));
        assert!(pos("t-bluebird-stand") < pos("t-antique"));

        // 4. Completed focus-project thread with action, running client thread
        //    with concrete medium action, and running review-ready PR all beat
        //    background focus work and hobby experiments, while operational
        //    categories stay honest (`blocked` includes antique, `review` excludes
        //    non-review actions).
        assert!(pos("t-tidewater-action") < pos("t-exp-pr"));
        assert!(pos("t-client-running") < pos("t-bluebird-stand"));
        assert!(pos("t-client-running") < pos("t-antique"));
        assert!(pos("t-client-pr-ready") < pos("t-bluebird-stand"));
        assert!(pos("t-client-pr-ready") < pos("t-antique"));
        assert_eq!(
            priority_tier(&threads[pos("t-client-running")], &focus),
            PriorityTier::OtherOpen
        );
        assert_eq!(
            priority_tier(&threads[pos("t-client-pr-ready")], &focus),
            PriorityTier::ReadyForReviewOrMerge
        );
        assert_eq!(
            priority_tier(&threads[pos("t-antique")], &focus),
            PriorityTier::BlockedOrBroken
        );
        assert_eq!(
            priority_tier(&threads[pos("t-29-juralink")], &focus),
            PriorityTier::OtherOpen
        );
        assert_eq!(
            priority_tier(&threads[pos("t-28-syncasso")], &focus),
            PriorityTier::OtherOpen
        );

        // 5. Completed focus-project thread with medium open stand lands in Tier 4 (focus), not Tier 5.
        assert_eq!(
            priority_tier(&threads[pos("t-bluebird-stand")], &focus),
            PriorityTier::ActiveInFocusProject
        );

        // 6. Low privé-vraag stays operationally in `category="waiting"` (it has a
        //    real live question), while `rank_band` keeps it below focus work!
        //    Even a `Low` waiting thread inside a focus project with failing PR
        //    checks must stay below `Medium` focus work (`t-bluebird-stand`).
        assert_eq!(
            priority_tier(&threads[pos("t-private-low")], &focus),
            PriorityTier::WaitingOnOwner
        );
        assert!(pos("t-bluebird-stand") < pos("t-private-low"));

        let mut low_focus_wait_failing =
            sample_thread("t-low-focus-wait-fail", "2026-12-17T20:30:00Z");
        low_focus_wait_failing.project_name = Some("tidewater".into());
        low_focus_wait_failing.status = "waiting".into();
        low_focus_wait_failing.waiting_for_input = true;
        low_focus_wait_failing.pending_question = Some("Wil je dit proefje bewaren?".into());
        low_focus_wait_failing.pull_requests.push(PullRequestInfo {
            number: 99,
            state: Some("open".into()),
            checks: Some("failing".into()),
            checks_unverified: false,
            repository: Some("alex/tidewater".into()),
            host: Some("github.com".into()),
        });
        attach_fresh_card_with_urgency(
            &mut low_focus_wait_failing,
            Some("Geef optioneel voorkeur door"),
            "Laag-prioriteit proefje in focusproject met falende PR",
            true,
            false,
            Urgency::Low,
        );
        assert_eq!(
            priority_tier(&low_focus_wait_failing, &focus),
            PriorityTier::WaitingOnOwner
        );
        let mut vs_medium_focus = vec![
            low_focus_wait_failing.clone(),
            threads[pos("t-bluebird-stand")].clone(),
        ];
        sort_threads(&mut vs_medium_focus, &focus);
        assert_eq!(vs_medium_focus[0].thread_id, "t-bluebird-stand");
        assert_eq!(vs_medium_focus[1].thread_id, "t-low-focus-wait-fail");

        // Same when status is `completed` with an open failing PR: must still
        // stay below `Medium` focus work while remaining in `category="waiting"`.
        let mut low_focus_completed_wait = low_focus_wait_failing;
        low_focus_completed_wait.thread_id = "t-low-focus-completed-wait".into();
        low_focus_completed_wait.status = "completed".into();
        let completed_fp = low_focus_completed_wait.summary_fingerprint();
        low_focus_completed_wait
            .card
            .as_mut()
            .unwrap()
            .summarized_fingerprint = Some(completed_fp);
        assert_eq!(
            priority_tier(&low_focus_completed_wait, &focus),
            PriorityTier::WaitingOnOwner
        );
        let mut vs_completed = vec![
            low_focus_completed_wait,
            threads[pos("t-bluebird-stand")].clone(),
        ];
        sort_threads(&mut vs_completed, &focus);
        assert_eq!(vs_completed[0].thread_id, "t-bluebird-stand");
        assert_eq!(vs_completed[1].thread_id, "t-low-focus-completed-wait");

        // 7. Completed low-urgency threads without action/PR sink to the very bottom,
        //    even when an older run failed or the project is a focus project.
        assert_eq!(
            priority_tier(&threads[pos("t-rewe")], &focus),
            PriorityTier::OtherOpen
        );
        assert_eq!(
            priority_tier(&threads[pos("t-3d-golf")], &focus),
            PriorityTier::OtherOpen
        );
        assert!(pos("t-private-low") < pos("t-rewe"));
        assert!(pos("t-private-low") < pos("t-3d-golf"));

        let mut done_focus_with_old_fail =
            sample_thread("t-done-focus-old-fail", "2026-12-17T21:00:00Z");
        done_focus_with_old_fail.project_name = Some("tidewater".into());
        done_focus_with_old_fail.status = "completed".into();
        done_focus_with_old_fail.latest_run_status = Some("failed".into());
        attach_fresh_card_with_urgency(
            &mut done_focus_with_old_fail,
            None,
            "Afgerond, oude fout al opgelost",
            false,
            false,
            Urgency::Low,
        );
        assert_eq!(
            priority_tier(&done_focus_with_old_fail, &focus),
            PriorityTier::OtherOpen
        );
        let mut focus_vs_low_action = vec![
            done_focus_with_old_fail,
            threads[pos("t-private-low")].clone(),
        ];
        sort_threads(&mut focus_vs_low_action, &focus);
        assert_eq!(focus_vs_low_action[0].thread_id, "t-private-low");
        assert_eq!(focus_vs_low_action[1].thread_id, "t-done-focus-old-fail");

        // Verify both formatters clearly expose urgency, focusproject tag, and action_for_owner.
        let index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads,
        };
        let triage = index.format_triage_for_locale_at(
            &TriageFilter::default(),
            &focus,
            1_700_000_020,
            Locale::Nl,
        );
        assert!(
            triage.contains("spoed: 2, wacht op jou: 3")
                && triage.contains(
                    "Actuele focusprojecten: QRT, Sparrow, tidewater, Bluebird Northwind."
                )
                && triage.contains("[spoed | T5 other | urgentie:high]")
                && triage.contains("[T1 waiting | urgentie:medium | focusproject]")
                && triage.contains("[T3 review | urgentie:medium | focusproject]")
                && triage.contains("[T4 focus | urgentie:medium | focusproject]")
                && triage.contains("[T5 other | urgentie:low]")
                && triage.contains("actie: Stuur paspoort- en visumstukken"),
            "{triage}"
        );
        // `category="waiting"`, `category="blocked"`, and `category="review"`
        // must reflect operational reality (not ranking band shortcuts).
        let only_waiting = index.format_triage_at(
            &TriageFilter {
                tier: Some(PriorityTier::WaitingOnOwner),
                ..TriageFilter::default()
            },
            &focus,
            1_700_000_020,
        );
        assert!(
            only_waiting.contains("id=t-qrt-wait")
                && only_waiting.contains("id=t-client-wait")
                && only_waiting.contains("id=t-private-low")
                && !only_waiting.contains("id=t-29-juralink")
                && !only_waiting.contains("id=t-28-syncasso"),
            "{only_waiting}"
        );
        let only_blocked = index.format_triage_at(
            &TriageFilter {
                tier: Some(PriorityTier::BlockedOrBroken),
                ..TriageFilter::default()
            },
            &focus,
            1_700_000_020,
        );
        assert!(
            only_blocked.contains("id=t-tidewater-broken")
                && only_blocked.contains("id=t-antique")
                && !only_blocked.contains("id=t-29-juralink"),
            "{only_blocked}"
        );
        let only_review = index.format_triage_at(
            &TriageFilter {
                tier: Some(PriorityTier::ReadyForReviewOrMerge),
                ..TriageFilter::default()
            },
            &focus,
            1_700_000_020,
        );
        assert!(
            only_review.contains("id=t-tidewater-action")
                && only_review.contains("id=t-client-pr-ready")
                && only_review.contains("id=t-exp-pr")
                && !only_review.contains("id=t-29-juralink")
                && !only_review.contains("id=t-28-syncasso")
                && !only_review.contains("id=t-client-running"),
            "{only_review}"
        );

        let briefing = index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &focus,
            None,
            None,
            LIVE_BRIEFING_MAX_CHARS,
            1_700_000_020,
        );
        assert!(briefing.chars().count() <= LIVE_BRIEFING_MAX_CHARS);
        assert!(briefing.len() <= 500, "briefing bytes = {}", briefing.len());
        assert!(
            briefing.contains("spoed: 2, wacht: 3")
                && briefing.contains("[spoed|high]")
                && briefing.contains("[wacht|medium|focus]")
                && briefing.contains("Juralink")
                && briefing.contains("Syncasso")
                && briefing.contains("Stuur paspoort")
                && briefing.contains("Kies marktplaatsmarge"),
            "{briefing}"
        );

        // Regression: 5 urgent CJK focus rows with distinguishing digits at the
        // tail of both title and action + a 60-char CJK focus line must stay
        // within 500 UTF-8 bytes and keep every shown row distinct (shedding
        // repeated project metadata before truncating titles).
        let cjk_focus =
            "日本語の非常に長いフォーカス目標テキストを確認して優先順位を維持します".repeat(2);
        let cjk_focus_projects = vec!["日本語プロジェクト".to_string()];
        let cjk_index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: (1..=5)
                .map(|i| {
                    let mut t =
                        sample_thread(&format!("cjk-{i}"), &format!("2026-12-17T15:0{i}:00Z"));
                    t.project_name = Some("日本語プロジェクト".into());
                    t.title = format!("緊急タスク確認案件{i}");
                    t.status = "completed".into();
                    attach_fresh_card_with_urgency(
                        &mut t,
                        Some(&format!("今日中に担当者へ確認{i}")),
                        "緊急対応が必要です",
                        false,
                        false,
                        Urgency::High,
                    );
                    t
                })
                .collect(),
        };
        let cjk_briefing = cjk_index.format_live_briefing_at(
            &cjk_focus_projects,
            Some(&cjk_focus),
            LIVE_BRIEFING_MAX_CHARS,
            1_700_000_020,
        );
        assert!(
            cjk_briefing.len() <= 500 && cjk_briefing.chars().count() <= LIVE_BRIEFING_MAX_CHARS,
            "CJK briefing exceeded cap: bytes={}, chars={}\n{cjk_briefing}",
            cjk_briefing.len(),
            cjk_briefing.chars().count()
        );
        let cjk_rows: Vec<&str> = cjk_briefing
            .lines()
            .filter(|line| line.starts_with("- ["))
            .collect();
        assert!(
            cjk_rows.len() >= 2,
            "CJK briefing should fit multiple distinct urgent rows:\n{cjk_briefing}"
        );
        let unique_cjk_rows: std::collections::HashSet<&str> = cjk_rows.iter().copied().collect();
        assert_eq!(
            unique_cjk_rows.len(),
            cjk_rows.len(),
            "CJK urgent rows collapsed to identical lines:\n{cjk_briefing}"
        );
        assert!(
            cjk_rows[0].contains("緊急タスク確認案件5")
                && cjk_rows[0].contains("今日中に担当者へ確認5")
                && cjk_rows[1].contains("緊急タスク確認案件4"),
            "CJK urgent rows lost distinguishing tail digits:\n{cjk_briefing}"
        );

        // Even longer 13-char CJK titles with tail digits must stay distinct too.
        let cjk_long_index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: (1..=5)
                .map(|i| {
                    let mut t =
                        sample_thread(&format!("cjk-long-{i}"), &format!("2026-12-17T15:0{i}:00Z"));
                    t.project_name = Some("日本語プロジェクト".into());
                    t.title = format!("緊急対応が必要な顧客案件{i}");
                    t.status = "completed".into();
                    attach_fresh_card_with_urgency(
                        &mut t,
                        Some(&format!("今日中に担当者へ確認{i}")),
                        "緊急対応が必要です",
                        false,
                        false,
                        Urgency::High,
                    );
                    t
                })
                .collect(),
        };
        let cjk_long_briefing = cjk_long_index.format_live_briefing_at(
            &cjk_focus_projects,
            Some(&cjk_focus),
            LIVE_BRIEFING_MAX_CHARS,
            1_700_000_020,
        );
        assert!(cjk_long_briefing.len() <= 500);
        let cjk_long_rows: Vec<&str> = cjk_long_briefing
            .lines()
            .filter(|line| line.starts_with("- ["))
            .collect();
        assert!(cjk_long_rows.len() >= 2, "{cjk_long_briefing}");
        let unique_long_rows: std::collections::HashSet<&str> =
            cjk_long_rows.iter().copied().collect();
        assert_eq!(
            unique_long_rows.len(),
            cjk_long_rows.len(),
            "Long CJK rows collapsed to identical lines:\n{cjk_long_briefing}"
        );
        assert!(
            cjk_long_rows[0].contains("緊急対応が必要な顧客案件5")
                && cjk_long_rows[1].contains("緊急対応が必要な顧客案件4"),
            "{cjk_long_briefing}"
        );

        // Even 15-char CJK titles that exceed the 210-weight cap with identical
        // actions must preserve their distinguishing tail digits!
        let cjk_very_long_index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: (1..=5)
                .map(|i| {
                    let mut t = sample_thread(
                        &format!("cjk-vlong-{i}"),
                        &format!("2026-12-17T15:0{i}:00Z"),
                    );
                    t.project_name = Some("日本語プロジェクト".into());
                    t.title = format!("緊急対応が必要な顧客案件確認{i}");
                    t.status = "completed".into();
                    attach_fresh_card_with_urgency(
                        &mut t,
                        Some("今日中に担当者へ確認してください"),
                        "緊急対応が必要です",
                        false,
                        false,
                        Urgency::High,
                    );
                    t
                })
                .collect(),
        };
        let cjk_very_long_briefing = cjk_very_long_index.format_live_briefing_at(
            &cjk_focus_projects,
            Some(&cjk_focus),
            LIVE_BRIEFING_MAX_CHARS,
            1_700_000_020,
        );
        assert!(cjk_very_long_briefing.len() <= 500);
        let cjk_very_long_rows: Vec<&str> = cjk_very_long_briefing
            .lines()
            .filter(|line| line.starts_with("- ["))
            .collect();
        assert!(cjk_very_long_rows.len() >= 2, "{cjk_very_long_briefing}");
        let unique_vlong_rows: std::collections::HashSet<&str> =
            cjk_very_long_rows.iter().copied().collect();
        assert_eq!(
            unique_vlong_rows.len(),
            cjk_very_long_rows.len(),
            "Very long CJK rows with identical actions collapsed:\n{cjk_very_long_briefing}"
        );
        assert!(
            cjk_very_long_rows[0].contains("認5") && cjk_very_long_rows[1].contains("認4"),
            "{cjk_very_long_briefing}"
        );

        // Regression: stale triage with both unverified CI categories and many
        // long rows must never exceed TRIAGE_MAX_CHARS.
        let mut worst_threads = Vec::new();
        for i in 0..90 {
            let mut t = sample_thread(
                &format!("worst-{i:03}"),
                &format!("2026-12-17T10:{:02}:00Z", i % 60),
            );
            t.project_name = Some("ZeerLangProjectNaamVoorTriage".into());
            t.title = format!("Uitgebreide thread titel voor stresstest nummer {i}");
            t.pull_requests.push(PullRequestInfo {
                number: if i == 0 { 10 } else { 42 },
                state: Some("open".into()),
                checks: None,
                checks_unverified: true,
                repository: Some(if i == 0 {
                    "alex/t3-voice".into()
                } else {
                    "acme/widget".into()
                }),
                host: Some(if i == 1 {
                    "gitlab.com".into()
                } else {
                    "github.com".into()
                }),
            });
            attach_fresh_card(
                &mut t,
                Some("Controleer alle openstaande wijzigingen voor release"),
                "Wacht op controle en terugkoppeling",
                false,
                true,
            );
            worst_threads.push(t);
        }
        let worst_index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: worst_threads,
        };
        let worst_triage =
            worst_index.format_triage_at(&TriageFilter::default(), &[], 1_700_000_000 + 45 * 60);
        assert!(
            worst_triage.chars().count() <= TRIAGE_MAX_CHARS,
            "worst-case triage took {} chars (limit {TRIAGE_MAX_CHARS})",
            worst_triage.chars().count()
        );
    }

    #[tokio::test]
    async fn summary_context_key_invalidates_cards_on_model_prompt_or_memory_change() {
        let openai = "https://api.openai.com/v1";
        let custom = "http://127.0.0.1:41234/v1";
        let ctx_luna_a =
            summary_context_key(openai, "gpt-6-luna", "v2", Some("Q4: tidewater pilot"));
        let ctx_terra_a =
            summary_context_key(openai, "gpt-6.1-terra", "v2", Some("Q4: tidewater pilot"));
        let ctx_luna_v3 =
            summary_context_key(openai, "gpt-6-luna", "v3", Some("Q4: tidewater pilot"));
        let ctx_luna_b = summary_context_key(openai, "gpt-6-luna", "v2", Some("Q4: QRT retour"));
        let ctx_none_openai = summary_context_key(openai, "gpt-6-luna", "v2", None);
        let ctx_none_custom = summary_context_key(custom, "gpt-6-luna", "v2", None);
        let ctx_none_openai_slash =
            summary_context_key("https://API.OpenAI.com/v1/", "gpt-6-luna", "v2", None);
        let ctx_path_upper =
            summary_context_key("https://proxy.example/TeamA", "gpt-6-luna", "v2", None);
        let ctx_path_lower =
            summary_context_key("https://proxy.example/teama", "gpt-6-luna", "v2", None);

        assert_ne!(ctx_luna_a, ctx_terra_a);
        assert_ne!(ctx_luna_a, ctx_luna_v3);
        assert_ne!(ctx_luna_a, ctx_luna_b);
        assert_ne!(ctx_luna_a, ctx_none_openai);
        // Switching endpoints against the same index with empty memory and same
        // model MUST produce a different key so mock/custom cards never cross
        // into an OpenAI session; path case is preserved while host/scheme are
        // normalized.
        assert_ne!(ctx_none_openai, ctx_none_custom);
        assert_ne!(ctx_path_upper, ctx_path_lower);
        assert_eq!(ctx_none_openai, ctx_none_openai_slash);
        assert!(ctx_luna_a.contains("|gpt-6-luna|v2|"));
        assert!(ctx_terra_a.contains("|gpt-6.1-terra|v2|"));
        assert!(ctx_none_openai.ends_with("|gpt-6-luna|v2|none"));
        assert!(!ctx_luna_a.contains("tidewater"));
        assert!(!ctx_none_custom.contains("127.0.0.1"));

        let mut thread = sample_thread("t1", "2026-12-17T12:00:00Z");
        attach_fresh_card(&mut thread, Some("Actie"), "Klaar", false, true);
        thread.card.as_mut().unwrap().summarized_context = Some(ctx_luna_a.clone());

        assert!(thread.has_fresh_card());
        assert!(thread.has_fresh_card_for_context(Some(&ctx_luna_a)));
        assert!(!thread.has_fresh_card_for_context(Some(&ctx_terra_a)));
        assert!(!thread.has_fresh_card_for_context(Some(&ctx_luna_b)));

        let (cards, stats) = collect_stale_cards_for_context(
            &[thread.clone()],
            Some(&ctx_terra_a),
            2,
            |t| async move {
                Ok(sample_card(
                    &t.updated_at,
                    Some("Nieuw"),
                    "Vernieuwd",
                    false,
                    true,
                ))
            },
        )
        .await;
        assert_eq!(stats.attempted, 1);
        assert_eq!(stats.succeeded, 1);
        assert_eq!(
            cards["t1"].summarized_context.as_deref(),
            Some(ctx_terra_a.as_str())
        );

        let mut index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(100),
            threads: vec![thread],
        };
        // Reject cards if expected context moved on before apply.
        assert_eq!(
            index.apply_cards_for_context(cards.clone(), &[], Some(&ctx_luna_b)),
            0
        );
        // Apply succeeds when context matches.
        assert_eq!(
            index.apply_cards_for_context(cards, &[], Some(&ctx_terra_a)),
            1
        );
        assert!(index.threads[0].has_fresh_card_for_context(Some(&ctx_terra_a)));
    }

    #[test]
    fn store_recovers_from_missing_corrupt_and_wrong_version_caches() {
        let (dir, store) = temp_store("recovery");

        assert!(store.load().threads.is_empty());
        assert_eq!(store.load_snapshot(), None, "missing");

        fs::create_dir_all(&dir).unwrap();
        fs::write(store.path(), b"{not valid json").unwrap();
        assert!(store.load().threads.is_empty());
        assert_eq!(store.load_snapshot(), None, "corrupt");

        fs::write(
            store.path(),
            br#"{"version":999,"threads":[{"thread_id":"x","title":"T","status":"running","updated_at":"2026"}]}"#,
        )
        .unwrap();
        assert!(store.load().threads.is_empty());
        assert_eq!(store.load_snapshot(), None, "incompatible version");

        // An empty but valid cache is a snapshot, unlike the cases above.
        store.save(&ThreadIndex::default()).unwrap();
        assert_eq!(store.load_snapshot(), Some(ThreadIndex::default()));

        let mut index = ThreadIndex::default();
        index
            .threads
            .push(sample_thread("t1", "2026-12-17T10:00:00Z"));
        store.save(&index).unwrap();
        assert_eq!(store.load(), index);
        assert_eq!(store.load_snapshot(), Some(index));

        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn credentials_including_spaced_assignments_are_redacted_or_omitted() {
        let redacted = sanitize_cached_text(
            "Gebruik Bearer opaqueToken98765 en password: myOpaquePassword1 en api_key = myOpaqueKey2",
        );
        assert!(!redacted.contains("opaqueToken98765"));
        assert!(!redacted.contains("myOpaquePassword1"));
        assert!(!redacted.contains("myOpaqueKey2"));

        assert_eq!(
            sanitize_excerpt(Some("password: opaquePassword999".into())),
            None
        );
        assert_eq!(
            sanitize_excerpt(Some("Normaal bericht zonder geheimen".into())),
            Some("Normaal bericht zonder geheimen".into())
        );
    }

    struct FakeSource {
        projects: Vec<ProjectRef>,
        listed: Mutex<Vec<ListedThread>>,
        snippets: Mutex<HashMap<String, Result<ThreadSnippet>>>,
        pr_statuses: Mutex<HashMap<(String, u64), Result<PullRequestStatus>>>,
        reads: Mutex<Vec<String>>,
        delay: Duration,
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    impl FakeSource {
        fn new(
            listed: Vec<ListedThread>,
            snippets: HashMap<String, Result<ThreadSnippet>>,
        ) -> Self {
            Self {
                projects: vec![ProjectRef {
                    id: "p1".into(),
                    name: "T3 Voice".into(),
                    path: None,
                    updated_at: None,
                }],
                listed: Mutex::new(listed),
                snippets: Mutex::new(snippets),
                pr_statuses: Mutex::new(HashMap::new()),
                reads: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
                in_flight: AtomicUsize::new(0),
                max_in_flight: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl IndexSource for FakeSource {
        async fn projects(&self) -> Result<Vec<ProjectRef>> {
            Ok(self.projects.clone())
        }

        async fn open_threads(&self) -> Result<Vec<ListedThread>> {
            Ok(self.listed.lock().unwrap().clone())
        }

        async fn read_thread_snippet(
            &self,
            thread_id: &str,
            _max_chars: usize,
        ) -> Result<ThreadSnippet> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            self.reads.lock().unwrap().push(thread_id.to_owned());
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            self.snippets
                .lock()
                .unwrap()
                .get(thread_id)
                .cloned()
                .unwrap_or_else(|| Ok(ThreadSnippet::default()))
        }

        async fn read_pr_status(
            &self,
            _host: Option<&str>,
            repository: &str,
            number: u64,
        ) -> Result<PullRequestStatus> {
            self.pr_statuses
                .lock()
                .unwrap()
                .get(&(repository.to_owned(), number))
                .cloned()
                .unwrap_or_else(|| Ok(PullRequestStatus::default()))
        }
    }

    fn listed(id: &str, updated_at: &str) -> ListedThread {
        ListedThread {
            pinned: None,
            thread_id: id.into(),
            project_id: Some("p1".into()),
            title: format!("Title {id}"),
            status: "running".into(),
            updated_at: updated_at.into(),
            waiting_for_input: false,
            pull_requests: Some(Vec::new()),
        }
    }

    #[tokio::test]
    async fn incremental_diff_reads_only_new_or_changed_and_prunes_settled() {
        let mut keep = sample_thread("keep", "2026-12-17T10:00:00Z");
        keep.project_id = Some("p1".into());
        keep.project_name = Some("T3 Voice".into());
        keep.title = "Title keep".into();
        keep.last_message_snippet = Some("Cached snippet".into());
        let mut keep_card = sample_card(
            "2026-12-17T10:00:00Z",
            None,
            "Cached AI state",
            false,
            false,
        );
        keep_card.summarized_fingerprint = Some(keep.summary_fingerprint());
        keep.card = Some(keep_card);

        let mut changed = sample_thread("changed", "2026-12-17T09:00:00Z");
        changed.last_message_snippet = Some("Old snippet".into());
        changed.card = Some(sample_card(
            "2026-12-17T09:00:00Z",
            None,
            "Old AI state",
            false,
            false,
        ));

        let settled = sample_thread("settled", "2026-12-17T08:00:00Z");

        let existing = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(100),
            threads: vec![keep, changed, settled],
        };

        let source = Arc::new(FakeSource::new(
            vec![
                ListedThread {
                    pinned: Some(true),
                    ..listed("keep", "2026-12-17T10:00:00Z")
                },
                listed("changed", "2026-12-17T12:00:00Z"),
                listed("brand-new", "2026-12-17T13:00:00Z"),
            ],
            HashMap::from([
                (
                    "changed".into(),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some("New snippet for changed".into()),
                        ..ThreadSnippet::default()
                    }),
                ),
                (
                    "brand-new".into(),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some("Hello new thread".into()),
                        ..ThreadSnippet::default()
                    }),
                ),
            ]),
        ));

        let (next, stats) = sync_open_threads(&existing, source.clone(), &[], 4)
            .await
            .unwrap();

        assert_eq!(
            stats,
            SyncStats {
                total: 3,
                added: 1,
                updated: 1,
                unchanged: 1,
                removed: 1,
                read_errors: 0,
                pr_checks_refreshed: 0,
            }
        );

        let mut reads = source.reads.lock().unwrap().clone();
        reads.sort();
        assert_eq!(reads, vec!["brand-new", "changed"]);
        assert!(next.threads.iter().all(|t| t.thread_id != "settled"));

        let kept = next.threads.iter().find(|t| t.thread_id == "keep").unwrap();
        assert_eq!(kept.pinned, Some(true));
        assert_eq!(kept.last_message_snippet.as_deref(), Some("Cached snippet"));
        assert!(kept.has_fresh_card());

        let upd = next
            .threads
            .iter()
            .find(|t| t.thread_id == "changed")
            .unwrap();
        assert!(upd.card.is_none());
        assert_eq!(upd.effective_summary(), Some("New snippet for changed"));
    }

    #[tokio::test]
    async fn retried_read_and_pr_check_update_invalidate_stale_cards() {
        let mut item = listed("t1", "2026-12-17T12:00:00Z");
        item.status = "completed".into();
        item.pull_requests = Some(vec![PullRequestInfo {
            number: 42,
            state: Some("open".into()),
            checks: None,
            checks_unverified: false,
            repository: Some("alex/t3-voice".into()),
            host: Some("github.com".into()),
        }]);

        let source = Arc::new(FakeSource::new(
            vec![item.clone()],
            HashMap::from([("t1".into(), Err(Error::Network("timeout".into())))]),
        ));
        source.pr_statuses.lock().unwrap().insert(
            ("alex/t3-voice".into(), 42),
            Ok(PullRequestStatus {
                state: Some("open".into()),
                checks: Some("passing".into()),
                checks_incomplete: false,
            }),
        );

        // 1. Initial read fails; `collect_stale_cards` skips summarizing incomplete reads.
        let (mut after_err, _) = sync_open_threads(&ThreadIndex::default(), source.clone(), &[], 2)
            .await
            .unwrap();
        let (skipped_cards, skipped_stats) =
            collect_stale_cards(&after_err.threads, 2, |_| async {
                panic!("must not summarize a thread whose snippet read failed")
            })
            .await;
        assert!(skipped_cards.is_empty());
        assert_eq!(skipped_stats.attempted, 0);

        // Even if an old card somehow existed from before the retry, a successful
        // retry with a new snippet invalidates it via fingerprint mismatch.
        let old_fp = after_err.threads[0].summary_fingerprint();
        let mut old_card = sample_card("2026-12-17T12:00:00Z", None, "Zonder snippet", false, true);
        old_card.summarized_fingerprint = Some(old_fp);
        after_err.threads[0].card = Some(old_card);

        // 2. Retry succeeds at the same `updated_at` -> old card expires!
        source.snippets.lock().unwrap().insert(
            "t1".into(),
            Ok(ThreadSnippet {
                last_message_snippet: Some("Hersteld na timeout".into()),
                ..ThreadSnippet::default()
            }),
        );
        let (mut after_ok, _) = sync_open_threads(&after_err, source.clone(), &[], 2)
            .await
            .unwrap();
        assert!(after_ok.threads[0].has_fresh_read());
        assert!(after_ok.threads[0].card.is_none());

        // Attach a fresh card for the passing-PR state.
        let passing_fp = after_ok.threads[0].summary_fingerprint();
        let mut fresh_card = sample_card(
            "2026-12-17T12:00:00Z",
            Some("Review PR #42"),
            "Klaar voor merge",
            false,
            true,
        );
        fresh_card.summarized_fingerprint = Some(passing_fp);
        after_ok.threads[0].card = Some(fresh_card);
        assert!(after_ok.threads[0].has_fresh_card());

        // 3. CI flips to failing at the same `updated_at` -> card expires AND tier becomes Tier 2!
        source.pr_statuses.lock().unwrap().insert(
            ("alex/t3-voice".into(), 42),
            Ok(PullRequestStatus {
                state: Some("open".into()),
                checks: Some("failing".into()),
                checks_incomplete: false,
            }),
        );
        let (after_fail, _) = sync_open_threads(&after_ok, source.clone(), &[], 2)
            .await
            .unwrap();
        assert!(after_fail.threads[0].card.is_none());
        assert_eq!(
            priority_tier(&after_fail.threads[0], &[]),
            PriorityTier::BlockedOrBroken
        );

        // 4. Unlinking the PR drops it from cache cleanly.
        let mut unlinked = item;
        unlinked.pull_requests = Some(Vec::new());
        *source.listed.lock().unwrap() = vec![unlinked];
        let (after_unlink, _) = sync_open_threads(&after_fail, source, &[], 2)
            .await
            .unwrap();
        assert!(after_unlink.threads[0].pull_requests.is_empty());
        assert_eq!(
            priority_tier(&after_unlink.threads[0], &[]),
            PriorityTier::OtherOpen
        );
    }

    #[tokio::test]
    async fn saved_cache_redacts_project_name_and_omits_credential_snippets() {
        let (dir, store) = temp_store("secrets");
        let mut t_cookie = listed("sec-cookie", "2026-12-17T12:03:00Z");
        t_cookie.title = "Debug Cookie: theme=dark; session=titleSession99".into();
        let mut t_backtick = listed("sec-backtick", "2026-12-17T12:04:00Z");
        t_backtick.title = "Check password: ``multi ` doubleBacktickTail88``".into();
        let mut t_escaped = listed("sec-escaped", "2026-12-17T12:05:00Z");
        t_escaped.title =
            r#"Log {\"user\":\"a\",\"password\":\"escapedPrefix\\\"escapedSuffix77\"}"#.into();

        let mut source = FakeSource::new(
            vec![
                listed("sec-spaced", "2026-12-17T12:00:00Z"),
                listed("sec-json", "2026-12-17T12:01:00Z"),
                listed("sec-quoted", "2026-12-17T12:02:00Z"),
                t_cookie,
                t_backtick,
                t_escaped,
            ],
            HashMap::from([
                (
                    "sec-spaced".into(),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some("Gebruik password: topSecretValue999".into()),
                        ..ThreadSnippet::default()
                    }),
                ),
                (
                    "sec-json".into(),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some(
                            r#"Payload {"user":"alex","password":"compactJsonSecret555"}"#.into(),
                        ),
                        ..ThreadSnippet::default()
                    }),
                ),
                (
                    "sec-quoted".into(),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some(
                            r#"Config password: "multi word quotedSecret666""#.into(),
                        ),
                        ..ThreadSnippet::default()
                    }),
                ),
                (
                    "sec-cookie".into(),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some(
                            "Cookie: theme=dark; session=snippetSession11".into(),
                        ),
                        ..ThreadSnippet::default()
                    }),
                ),
                (
                    "sec-backtick".into(),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some(
                            "password: `multi word snippetBacktick22`".into(),
                        ),
                        ..ThreadSnippet::default()
                    }),
                ),
                (
                    "sec-escaped".into(),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some(r#"{\"password\":\"snippetEscaped33\"}"#.into()),
                        ..ThreadSnippet::default()
                    }),
                ),
            ]),
        );
        source.projects = vec![ProjectRef {
            id: "p1".into(),
            name: r#"Project {"password":"projectJsonSecret888"} password: "second word projectQuoted777""#
                .into(),
            path: None,
            updated_at: None,
        }];
        let source = Arc::new(source);

        let (index, _) = sync_open_threads(&ThreadIndex::default(), source, &[], 2)
            .await
            .unwrap();
        store.save(&index).unwrap();
        let raw = fs::read_to_string(store.path()).unwrap();
        for forbidden in [
            "topSecretValue999",
            "compactJsonSecret555",
            "quotedSecret666",
            "projectJsonSecret888",
            "projectQuoted777",
            "titleSession99",
            "doubleBacktickTail88",
            "escapedPrefix",
            "escapedSuffix77",
            "snippetSession11",
            "snippetBacktick22",
            "snippetEscaped33",
        ] {
            assert!(!raw.contains(forbidden), "leaked {forbidden} into cache");
        }
        assert!(
            index
                .threads
                .iter()
                .all(|t| t.last_message_snippet.is_none())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_concurrency_and_partial_errors_are_bounded_and_isolated() {
        let items: Vec<ListedThread> = (0..8)
            .map(|i| listed(&format!("t{i}"), &format!("2026-12-17T10:0{i}:00Z")))
            .collect();
        let mut snippets = HashMap::new();
        for i in 0..8 {
            if i == 3 {
                snippets.insert(format!("t{i}"), Err(Error::Network("timeout".into())));
            } else {
                snippets.insert(
                    format!("t{i}"),
                    Ok(ThreadSnippet {
                        last_message_snippet: Some(format!("msg {i}")),
                        ..ThreadSnippet::default()
                    }),
                );
            }
        }
        let mut source = FakeSource::new(items, snippets);
        source.delay = Duration::from_millis(20);
        let source = Arc::new(source);

        let (next, stats) = sync_open_threads(&ThreadIndex::default(), source.clone(), &[], 3)
            .await
            .unwrap();

        assert_eq!(stats.total, 8);
        assert_eq!(stats.read_errors, 1);
        assert!(source.max_in_flight.load(Ordering::SeqCst) <= 3);
        assert_eq!(next.threads.len(), 8);
        let failed = next.threads.iter().find(|t| t.thread_id == "t3").unwrap();
        assert!(failed.last_message_snippet.is_none());
    }

    #[tokio::test]
    async fn summarize_respects_concurrency_and_falls_back_to_option_a_on_error() {
        let mut index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1),
            threads: (0..6)
                .map(|i| sample_thread(&format!("t{i}"), &format!("2026-12-17T10:0{i}:00Z")))
                .collect(),
        };
        let fp0 = index.threads[0].summary_fingerprint();
        let mut card0 = sample_card("2026-12-17T10:00:00Z", None, "Al samengevat", false, false);
        card0.summarized_fingerprint = Some(fp0);
        index.threads[0].card = Some(card0);

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_cb = in_flight.clone();
        let max_cb = max_in_flight.clone();

        let stats = summarize_stale_cards(&mut index, &[], 3, move |thread| {
            let in_flight = in_flight_cb.clone();
            let max_in_flight = max_cb.clone();
            async move {
                let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                if thread.thread_id == "t2" {
                    return Err(Error::Network("mock failure".into()));
                }
                let waiting = thread.thread_id == "t1";
                Ok(Card {
                    goal: format!("Goal {}", thread.thread_id),
                    state: format!("AI state {}", thread.thread_id),
                    action_for_owner: waiting.then(|| "Beantwoord de open vraag".to_string()),
                    waiting_for_answer: waiting,
                    ready_for_review_or_settle: false,
                    urgency: Urgency::Medium,
                    reason: "ok".into(),
                    summarized_updated_at: thread.updated_at,
                    summarized_fingerprint: None,
                    summarized_context: None,
                    language: None,
                })
            }
        })
        .await;

        assert_eq!(
            stats,
            SummaryStats {
                attempted: 5,
                succeeded: 4,
                failed: 1,
            }
        );
        assert!(max_in_flight.load(Ordering::SeqCst) <= 3);

        assert_eq!(index.threads[0].thread_id, "t1");
        assert_eq!(index.threads[0].effective_summary(), Some("AI state t1"));

        let t2 = index.threads.iter().find(|t| t.thread_id == "t2").unwrap();
        assert!(t2.card.is_none());
        assert_eq!(t2.effective_summary(), Some("Laatste bericht van t2"));
    }

    #[test]
    fn apply_cards_discards_cards_whose_revision_or_fingerprint_is_missing_or_mismatched() {
        let mut index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1),
            threads: vec![sample_thread("t1", "2026-12-17T12:00:00Z")],
        };
        // Card missing fingerprint (e.g. legacy cache) must be treated as stale.
        index.threads[0].card = Some(sample_card(
            "2026-12-17T12:00:00Z",
            Some("Review"),
            "Checks passed.",
            false,
            true,
        ));
        assert!(!index.threads[0].has_fresh_card());
        assert_eq!(
            index.threads[0].effective_summary(),
            Some("Laatste bericht van t1")
        );
        assert_eq!(
            priority_tier(&index.threads[0], &[]),
            PriorityTier::OtherOpen
        );
        index.threads[0].card = None;

        let missing_fp = HashMap::from([(
            "t1".into(),
            sample_card("2026-12-17T12:00:00Z", None, "Legacy", false, false),
        )]);
        assert_eq!(index.apply_cards(missing_fp, &[]), 0);

        let stale_ts = HashMap::from([(
            "t1".into(),
            sample_card("2026-12-17T11:00:00Z", None, "Oud kaartje", false, false),
        )]);
        assert_eq!(index.apply_cards(stale_ts, &[]), 0);

        let mut stale_fp = sample_card("2026-12-17T12:00:00Z", None, "Oud fp", false, false);
        stale_fp.summarized_fingerprint = Some("deadbeef".into());
        assert_eq!(
            index.apply_cards(HashMap::from([("t1".into(), stale_fp)]), &[]),
            0
        );
        assert!(index.threads[0].card.is_none());

        let mut fresh = sample_card("2026-12-17T12:00:00Z", None, "Nieuw kaartje", false, false);
        fresh.summarized_fingerprint = Some(index.threads[0].summary_fingerprint());
        assert_eq!(
            index.apply_cards(HashMap::from([("t1".into(), fresh)]), &[]),
            1
        );
        assert_eq!(index.threads[0].effective_summary(), Some("Nieuw kaartje"));
    }

    fn priority_fixture(ctx: &str) -> (ThreadIndex, Vec<String>) {
        let focus = vec!["T3 Voice".to_string()];
        let mut threads = Vec::new();
        let mut push = |id: &str,
                        project: &str,
                        title: &str,
                        status: &str,
                        updated_at: &str,
                        action: Option<&str>,
                        urgency: Urgency,
                        edit: &dyn Fn(&mut IndexedThread)| {
            let mut t = sample_thread(id, updated_at);
            t.project_name = Some(project.into());
            t.project_id = Some(format!("p-{project}"));
            t.title = title.into();
            t.status = status.into();
            edit(&mut t);
            let ready = t.has_open_pr() && status == "completed" && !t.has_failing_pr_checks();
            attach_fresh_card_with_urgency(&mut t, action, "Stand", false, ready, urgency);
            t.card.as_mut().unwrap().summarized_context = Some(ctx.into());
            threads.push(t);
        };
        let pr = |number: u64, checks: &str| PullRequestInfo {
            number,
            state: Some("open".into()),
            checks: Some(checks.into()),
            checks_unverified: false,
            repository: Some("alex/repo".into()),
            host: Some("github.com".into()),
        };
        let none = |_: &mut IndexedThread| {};
        push(
            "b1",
            "Webshop",
            "Checkout",
            "completed",
            "2026-12-17T10:00:00Z",
            Some("Fix checkout"),
            Urgency::High,
            &|t| t.pull_requests.push(pr(42, "failing")),
        );
        push(
            "w1",
            "T3 Voice",
            "Cache TTL",
            "waiting",
            "2026-12-17T11:00:00Z",
            Some("Kies TTL"),
            Urgency::Medium,
            &|t| {
                t.waiting_for_input = true;
                t.pending_question = Some("Welke TTL?".into());
            },
        );
        push(
            "r1",
            "T3 Voice",
            "PR 6",
            "completed",
            "2026-12-17T12:00:00Z",
            Some("Review PR 6"),
            Urgency::Medium,
            &|t| t.pull_requests.push(pr(6, "passing")),
        );
        push(
            "f1",
            "T3 Voice",
            "Briefing",
            "running",
            "2026-12-17T13:00:00Z",
            None,
            Urgency::Medium,
            &none,
        );
        push(
            "o1",
            "Hobby",
            "Hobbyspel",
            "running",
            "2026-12-17T14:00:00Z",
            None,
            Urgency::Low,
            &none,
        );
        // Only c1 is a conservative close candidate.
        push(
            "c1",
            "Hobby",
            "Oude zoekchat",
            "completed",
            "2026-12-17T09:00:00Z",
            None,
            Urgency::Low,
            &none,
        );
        // Focus project: never suggested for closing.
        push(
            "c2",
            "T3 Voice",
            "Oude notitie",
            "completed",
            "2026-12-17T08:00:00Z",
            None,
            Urgency::Low,
            &none,
        );
        // Failed run: never suggested for closing.
        push(
            "c3",
            "Hobby",
            "Kapotte run",
            "completed",
            "2026-12-17T07:00:00Z",
            None,
            Urgency::Low,
            &|t| t.latest_run_status = Some("failed".into()),
        );
        let index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads,
        };
        (index, focus)
    }

    #[test]
    fn refresh_precomputes_priorities_for_a_complete_briefing_and_falls_back_honestly() {
        let ctx = "ctx-a";
        let (mut index, focus) = priority_fixture(ctx);
        assert!(
            index.valid_priorities(&focus, Some(ctx)).is_none(),
            "no digest before refresh"
        );
        index.refresh_priorities(&focus, Some(ctx));

        let digest = index
            .valid_priorities(&focus, Some(ctx))
            .expect("fresh digest")
            .clone();
        assert!(digest.complete);
        let order: Vec<_> = index
            .threads
            .iter()
            .map(|thread| thread.thread_id.as_str())
            .collect();
        assert_eq!(order, ["b1", "w1", "r1", "f1", "o1", "c2", "c1", "c3"]);
        assert_eq!(digest.close_candidates, vec!["c1"]);
        let counts: Vec<(&str, usize)> = digest
            .per_project
            .iter()
            .map(|entry| (entry.project.as_str(), entry.count))
            .collect();
        assert_eq!(counts, vec![("T3 Voice", 4), ("Hobby", 3), ("Webshop", 1)]);
        // The digest stores ids and counts only, never extra private text.
        let digest_json = serde_json::to_string(&digest).unwrap();
        assert!(!digest_json.contains("Fix checkout") && !digest_json.contains("Oude zoekchat"));

        // The digest survives a cache round-trip and stays valid.
        let (dir, store) = temp_store("priority-digest");
        store.save(&index).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.valid_priorities(&focus, Some(ctx)), Some(&digest));
        let _ = fs::remove_dir_all(&dir);

        let now = 1_700_000_030;
        let briefing = index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &focus,
            None,
            Some(ctx),
            LIVE_BRIEFING_MAX_CHARS,
            now,
        );
        assert!(
            briefing.starts_with(
                "T3-prioriteiten (volledig, zojuist): 8 open; spoed: 1, wacht: 1, stuk: 1, review: 1.\n"
            ),
            "{briefing}"
        );
        assert!(
            briefing.contains("\nPer project: T3 Voice 4, Hobby 3, Webshop 1.\n"),
            "{briefing}"
        );
        assert!(
            briefing.contains("\nAfronden (advies): Oude zoekchat.\n"),
            "{briefing}"
        );
        let mut last = 0;
        for title in ["Checkout", "Cache TTL", "PR 6", "Briefing", "Hobbyspel"] {
            let pos = briefing
                .find(title)
                .unwrap_or_else(|| panic!("missing top row {title}: {briefing}"));
            assert!(pos > last, "top five out of order at {title}: {briefing}");
            last = pos;
        }
        assert!(
            briefing
                .lines()
                .any(|row| row.contains("Checkout") && row.contains(": Reden")),
            "concrete reason: {briefing}"
        );
        assert!(!briefing.contains("meer)"), "all five rows fit: {briefing}");
        assert!(!briefing.contains("Oude notitie") && !briefing.contains("Kapotte run"));
        assert!(
            briefing.chars().count() <= LIVE_BRIEFING_MAX_CHARS,
            "{briefing}"
        );
        assert!(
            briefing_weight(&briefing) <= LIVE_BRIEFING_MAX_WEIGHT,
            "{briefing}"
        );

        assert!(
            index
                .format_live_briefing_for_locale_and_context_at(
                    Locale::Nl,
                    &focus,
                    None,
                    Some(ctx),
                    200,
                    now
                )
                .starts_with("T3-overzicht")
        );
        // With a focus line the briefing still fits its budget.
        let with_focus = index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &focus,
            Some("Q4: T3 Voice afronden en webshop stabiel"),
            Some(ctx),
            LIVE_BRIEFING_MAX_CHARS,
            now,
        );
        assert!(
            with_focus.starts_with("T3-prioriteiten (volledig"),
            "{with_focus}"
        );
        assert!(with_focus.contains("\nFocus: "), "{with_focus}");
        assert!(with_focus.chars().count() <= LIVE_BRIEFING_MAX_CHARS);
        assert!(briefing_weight(&with_focus) <= LIVE_BRIEFING_MAX_WEIGHT);

        let plain = |idx: &ThreadIndex, focus: &[String], ctx: Option<&str>, now: u64| {
            idx.format_live_briefing_for_locale_and_context_at(
                Locale::Nl,
                focus,
                None,
                ctx,
                LIVE_BRIEFING_MAX_CHARS,
                now,
            )
        };
        // Changed summarizer/memory context.
        assert!(plain(&index, &focus, Some("ctx-b"), now).starts_with("T3-overzicht ("));
        // Callers that do not pass a context never get the complete form.
        assert!(
            index
                .format_live_briefing_for_locale_and_context_at(
                    Locale::Nl,
                    &focus,
                    None,
                    None,
                    LIVE_BRIEFING_MAX_CHARS,
                    now
                )
                .starts_with("T3-overzicht (")
        );
        // Changed focus projects.
        let webshop = vec!["Webshop".to_string()];
        assert!(plain(&index, &webshop, Some(ctx), now).starts_with("T3-overzicht ("));
        // Stale snapshot.
        let stale = plain(
            &index,
            &focus,
            Some(ctx),
            1_700_000_000 + INDEX_STALE_AFTER_SECS + 1,
        );
        assert!(stale.starts_with("T3-overzicht (verouderd"), "{stale}");
        assert!(stale.contains("gebruik backend"), "{stale}");
        // A thread changed after the refresh.
        let mut changed = index.clone();
        changed.threads[0].last_message_snippet = Some("Nieuw bericht".into());
        assert!(plain(&changed, &focus, Some(ctx), now).starts_with("T3-overzicht ("));
        // A card expired after the refresh (e.g. memory changed).
        let mut expired = index.clone();
        expired.threads[3].card = None;
        assert!(plain(&expired, &focus, Some(ctx), now).starts_with("T3-overzicht ("));
        // Incomplete enrichment at refresh time.
        let (mut incomplete, _) = priority_fixture(ctx);
        incomplete.threads[2].card = None;
        incomplete.refresh_priorities(&focus, Some(ctx));
        assert!(!incomplete.priorities.as_ref().unwrap().complete);
        assert!(plain(&incomplete, &focus, Some(ctx), now).starts_with("T3-overzicht ("));
        // Unverified PR checks.
        let (mut unverified, _) = priority_fixture(ctx);
        unverified.threads[0].pull_requests[0].checks_unverified = true;
        for t in &mut unverified.threads {
            let fp = t.summary_fingerprint();
            if let Some(card) = t.card.as_mut() {
                card.summarized_fingerprint = Some(fp);
            }
        }
        unverified.refresh_priorities(&focus, Some(ctx));
        assert!(plain(&unverified, &focus, Some(ctx), now).starts_with("T3-overzicht ("));
        // Old caches without a digest keep the plain form.
        let mut legacy = index.clone();
        legacy.priorities = None;
        assert!(plain(&legacy, &focus, Some(ctx), now).starts_with("T3-overzicht ("));
    }

    #[test]
    fn busy_sidebar_keeps_five_named_priorities_with_reasons() {
        let (mut index, focus) = priority_fixture("ctx-a");
        for (i, thread) in index.threads.iter_mut().enumerate() {
            thread.title = format!("Taak {i}: afronden van de controle voor klant {i}");
            if i == 6 {
                thread.project_id = Some("four".into());
                thread.project_name = Some("Vierde project".into());
            }
            let fingerprint = thread.summary_fingerprint();
            let card = thread.card.as_mut().unwrap();
            card.reason = format!("Reden {i} met aanvullende klantcontext en een deadline");
            card.summarized_fingerprint = Some(fingerprint);
        }
        index.refresh_priorities(&focus, Some("ctx-a"));
        let text = index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &focus,
            Some("Werk vandaag eerst aan de belangrijkste klantprojecten"),
            Some("ctx-a"),
            480,
            1_700_000_120,
        );
        assert!(
            text.starts_with("T3-prioriteiten (volledig")
                && text.contains("overig")
                && text.contains("Focus:"),
            "{text}"
        );
        assert_eq!(index.priorities.as_ref().unwrap().close_candidates.len(), 2);
        for (i, row) in text.lines().skip(4).enumerate() {
            assert!(
                row.contains(&format!("Taak {i}")) && row.contains(&format!(": Reden {i}")),
                "{row}"
            );
        }
        assert_eq!(text.lines().count(), 9);
        assert!(text.chars().count() <= 480 && briefing_weight(&text) <= LIVE_BRIEFING_MAX_WEIGHT);
    }

    #[test]
    fn a_colon_in_a_title_cannot_substitute_for_a_missing_reason() {
        let (mut index, focus) = priority_fixture("ctx-a");
        let thread = &mut index.threads[0];
        thread.title = "Fix: checkout".into();
        let fingerprint = thread.summary_fingerprint();
        let card = thread.card.as_mut().unwrap();
        card.summarized_fingerprint = Some(fingerprint);
        card.reason.clear();
        index.refresh_priorities(&focus, Some("ctx-a"));
        let text = index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &focus,
            None,
            Some("ctx-a"),
            480,
            1_700_000_030,
        );
        assert!(text.starts_with("T3-overzicht"), "{text}");
    }

    #[test]
    fn ambiguous_projects_or_close_titles_require_lookup() {
        let ctx = Some("ctx-a");
        for duplicate_project in [true, false] {
            let (mut index, focus) = priority_fixture("ctx-a");
            let thread = &mut index.threads[4];
            if duplicate_project {
                thread.project_id = Some("other-hobby".into());
            } else {
                thread.title = "OUDE ZOEKCHAT".into();
            }
            let fingerprint = thread.summary_fingerprint();
            thread.card.as_mut().unwrap().summarized_fingerprint = Some(fingerprint);
            index.refresh_priorities(&focus, ctx);
            let digest = index.valid_priorities(&focus, ctx).unwrap();
            assert!(!digest.complete);
            if duplicate_project {
                assert_eq!(digest.per_project.len(), 4);
            } else {
                assert!(digest.close_candidates.is_empty());
            }
            assert!(
                index
                    .format_live_briefing_for_locale_and_context_at(
                        Locale::Nl,
                        &focus,
                        None,
                        ctx,
                        480,
                        1_700_000_030
                    )
                    .starts_with("T3-overzicht")
            );
        }
    }

    #[test]
    fn close_candidates_are_conservative_and_never_include_unread_or_stale_threads() {
        let ctx = "ctx-a";
        let (mut index, focus) = priority_fixture(ctx);
        // c1 has a newer revision that was not read yet: no advice.
        let c1 = index
            .threads
            .iter_mut()
            .find(|t| t.thread_id == "c1")
            .unwrap();
        c1.last_read_updated_at = Some("2026-12-17T08:59:00Z".into());
        index.refresh_priorities(&focus, Some(ctx));
        let digest = index.priorities.as_ref().unwrap();
        assert!(digest.close_candidates.is_empty());
        assert!(!digest.complete);

        // Without a fresh card for the current context: no advice.
        let (mut other_ctx, focus) = priority_fixture(ctx);
        other_ctx.refresh_priorities(&focus, Some("ctx-b"));
        let digest = other_ctx.priorities.as_ref().unwrap();
        assert!(digest.close_candidates.is_empty());
        assert!(!digest.complete);
    }

    #[test]
    fn live_briefing_summarizes_counts_optional_focus_and_top_five_within_limit() {
        let empty = ThreadIndex::default();
        assert_eq!(
            empty.format_live_briefing(&[], None, LIVE_BRIEFING_MAX_CHARS),
            ""
        );
        assert_eq!(
            empty.format_live_briefing(&[], Some("Vandaag afronden: PR 3"), 100),
            "Focus: Vandaag afronden: PR 3"
        );

        let focus = vec!["T3 Voice".to_string()];
        let mut t1 = sample_thread("t1", "2026-12-17T15:00:00Z");
        t1.project_name = Some("T3 Voice".into());
        t1.title = "Caching strategie".into();
        t1.status = "waiting".into();
        t1.waiting_for_input = true;
        t1.pending_question = Some("Welke TTL wil je?".into());
        attach_fresh_card(
            &mut t1,
            Some("Kies TTL voor cache"),
            "Wacht op keuze",
            true,
            false,
        );

        let mut t2 = sample_thread("t2", "2026-12-17T14:00:00Z");
        t2.project_name = Some("Webshop".into());
        t2.title = "Checkout fix".into();
        t2.status = "completed".into();
        t2.pull_requests.push(PullRequestInfo {
            number: 42,
            state: Some("open".into()),
            checks: Some("failing".into()),
            checks_unverified: false,
            repository: Some("alex/storefront".into()),
            host: Some("github.com".into()),
        });
        t2.last_message_snippet = Some("Clippy faalt op checkout.rs".into());

        let mut t3 = sample_thread("t3", "2026-12-17T13:00:00Z");
        t3.project_name = Some("T3 Voice".into());
        t3.title = "PR 3 briefing".into();
        t3.status = "completed".into();
        t3.pull_requests.push(PullRequestInfo {
            number: 6,
            state: Some("open".into()),
            checks: Some("passing".into()),
            checks_unverified: false,
            repository: Some("alex/t3-voice".into()),
            host: Some("github.com".into()),
        });
        attach_fresh_card(
            &mut t3,
            Some("Review en merge PR 6"),
            "Klaar voor review",
            false,
            true,
        );

        let mut t4 = sample_thread("t4", "2026-12-17T12:00:00Z");
        t4.project_name = Some("T3 Voice".into());
        t4.title = "Audio tuning".into();
        t4.status = "running".into();

        let mut t5 = sample_thread("t5", "2026-12-17T11:00:00Z");
        t5.title = "Andere klus".into();
        t5.status = "running".into();

        let mut t6 = sample_thread("t6", "2026-12-17T10:00:00Z");
        t6.title = "Zesde thread die niet in top vijf past".into();
        t6.status = "idle".into();

        let index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: vec![t6, t5, t4, t3, t2, t1],
        };

        // Fresh snapshot (30 s old): no staleness warning, all 7 lines fit.
        let briefing = index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &focus,
            Some("Focus op T3 Voice release"),
            None,
            LIVE_BRIEFING_MAX_CHARS,
            1_700_000_030,
        );
        assert!(briefing.chars().count() <= LIVE_BRIEFING_MAX_CHARS);
        assert!(!briefing.contains('—'), "briefing must not use em dashes");
        assert!(!briefing.contains("verouderd"), "{briefing}");
        let lines: Vec<&str> = briefing.lines().collect();
        assert_eq!(lines.len(), 7, "{briefing}");
        assert!(
            lines[0].contains("zojuist")
                && lines[0].contains("6 open")
                && lines[0].contains("wacht: 1")
                && lines[0].contains("stuk: 1")
                && lines[0].contains("review: 1")
                && lines[0].contains("lopend: 2"),
            "{}",
            lines[0]
        );
        assert_eq!(lines[1], "Focus: Focus op T3 Voice release");
        assert!(lines[2].contains("Caching strategie") && lines[2].contains("Kies TTL voor cache"));
        assert!(
            lines[3].contains("Checkout fix")
                && lines[3].contains("PR#42")
                && lines[3].contains("Clippy faalt")
        );
        assert!(lines[4].contains("PR 3 briefing") && lines[4].contains("Review en merge PR 6"));
        assert!(lines[5].contains("Audio tuning"));
        assert!(lines[6].contains("Andere klus"));
        assert!(!briefing.contains("Zesde thread"));

        // Stale snapshot (25 min old): explicitly flags staleness and backend routing.
        let stale = index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &focus,
            None,
            None,
            LIVE_BRIEFING_MAX_CHARS,
            1_700_000_000 + 25 * 60,
        );
        assert!(
            stale.contains("verouderd") && stale.contains("25 min geleden"),
            "{stale}"
        );

        // Running thread with failing PR checks is counted in both `stuk` and `lopend`.
        let mut running_broken = sample_thread("rb", "2026-12-17T15:00:00Z");
        running_broken.status = "running".into();
        running_broken.pull_requests.push(PullRequestInfo {
            number: 7,
            state: Some("open".into()),
            checks: Some("failing".into()),
            checks_unverified: false,
            repository: Some("alex/t3-voice".into()),
            host: None,
        });
        let rb_index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: vec![running_broken],
        };
        let rb_briefing = rb_index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &[],
            None,
            None,
            LIVE_BRIEFING_MAX_CHARS,
            1_700_000_010,
        );
        assert!(
            rb_briefing.contains("1 open")
                && rb_briefing.contains("stuk: 1")
                && rb_briefing.contains("lopend: 1"),
            "{rb_briefing}"
        );

        // Five long waiting rows still all fit within LIVE_BRIEFING_MAX_CHARS.
        let five_waiting = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: (1..=5)
                .map(|i| {
                    let mut t = sample_thread(&format!("w{i}"), &format!("2026-12-17T15:0{i}:00Z"));
                    t.project_name = Some(format!("ProjectNaam{i}"));
                    t.title = format!("Lange thread titel nummer {i}");
                    t.status = "waiting".into();
                    t.waiting_for_input = true;
                    t.pending_question = Some(format!(
                        "Beantwoord deze uitgebreide beslissingsvraag voor item {i}?"
                    ));
                    t
                })
                .collect(),
        };
        let five_out = five_waiting.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &[],
            None,
            None,
            LIVE_BRIEFING_MAX_CHARS,
            1_700_000_010,
        );
        assert!(five_out.chars().count() <= LIVE_BRIEFING_MAX_CHARS);
        assert_eq!(five_out.lines().count(), 6, "{five_out}");
        assert!(!five_out.contains("meer)"), "{five_out}");

        // Freshness TTL boundary checks (must never panic when age > INDEX_STALE_AFTER_SECS).
        assert_eq!(
            index.fresh_remaining_secs(1_700_000_000),
            Some(INDEX_STALE_AFTER_SECS)
        );
        assert_eq!(
            index.fresh_remaining_secs(1_700_000_000 + INDEX_STALE_AFTER_SECS - 1),
            Some(1)
        );
        assert_eq!(
            index.fresh_remaining_secs(1_700_000_000 + INDEX_STALE_AFTER_SECS),
            Some(1)
        );
        assert_eq!(
            index.fresh_remaining_secs(1_700_000_000 + INDEX_STALE_AFTER_SECS + 1),
            None
        );
        assert_eq!(empty.fresh_remaining_secs(1_700_000_000), None);

        // Tight cap explicitly reports omitted rows instead of dropping silently.
        let tight = index.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &focus,
            None,
            None,
            220,
            1_700_000_030,
        );
        assert!(tight.chars().count() <= 220);
        assert!(tight.contains("6 open"));
        assert!(tight.contains("meer)"), "{tight}");
        assert!(!tight.contains("Focus:"));
    }

    #[tokio::test]
    async fn failed_pr_refresh_marks_checks_unverified_and_alerts_both_layers() {
        let mut item = listed("t1", "2026-12-17T12:00:00Z");
        item.status = "completed".into();
        item.pull_requests = Some(vec![PullRequestInfo {
            number: 42,
            state: Some("open".into()),
            checks: None,
            checks_unverified: false,
            repository: Some("alex/t3-voice".into()),
            host: Some("github.com".into()),
        }]);

        let source = Arc::new(FakeSource::new(
            vec![item.clone()],
            HashMap::from([(
                "t1".into(),
                Ok(ThreadSnippet {
                    last_message_snippet: Some("PR klaar".into()),
                    ..ThreadSnippet::default()
                }),
            )]),
        ));
        source.pr_statuses.lock().unwrap().insert(
            ("alex/t3-voice".into(), 42),
            Ok(PullRequestStatus {
                state: Some("open".into()),
                checks: Some("failing".into()),
                checks_incomplete: false,
            }),
        );

        let (initial, _) = sync_open_threads(&ThreadIndex::default(), source.clone(), &[], 2)
            .await
            .unwrap();
        assert_eq!(
            priority_tier(&initial.threads[0], &[]),
            PriorityTier::BlockedOrBroken
        );
        assert!(!initial.has_unverified_pr_checks());

        // Next sync: thread list succeeds, but live PR refresh fails.
        source.pr_statuses.lock().unwrap().insert(
            ("alex/t3-voice".into(), 42),
            Err(Error::Network("github rate limit".into())),
        );
        let (after_fail, _) = sync_open_threads(&initial, source.clone(), &[], 2)
            .await
            .unwrap();
        assert!(after_fail.threads[0].pull_requests[0].checks_unverified);
        assert!(!after_fail.threads[0].pull_requests[0].has_failing_checks());
        assert_eq!(
            priority_tier(&after_fail.threads[0], &[]),
            PriorityTier::ReadyForReviewOrMerge
        );
        assert!(after_fail.has_unverified_pr_checks());

        let now = after_fail.synced_at_epoch_secs.unwrap() + 10;
        let briefing = after_fail.format_live_briefing_for_locale_and_context_at(
            Locale::Nl,
            &[],
            None,
            None,
            LIVE_BRIEFING_MAX_CHARS,
            now,
        );
        assert!(
            briefing.contains("PR-checks ongeverifieerd") && briefing.contains("stuk: 0"),
            "{briefing}"
        );
        let triage =
            after_fail.format_triage_for_locale_at(&TriageFilter::default(), &[], now, Locale::Nl);
        assert!(
            triage.contains("PR-checks deels ongeverifieerd")
                && triage.contains("pull_request_read")
                && triage.contains("checks:ongeverifieerd")
                && triage.contains("repo:alex/t3-voice"),
            "{triage}"
        );

        // Once PR refresh recovers, checks are verified again.
        source.pr_statuses.lock().unwrap().insert(
            ("alex/t3-voice".into(), 42),
            Ok(PullRequestStatus {
                state: Some("open".into()),
                checks: Some("passing".into()),
                checks_incomplete: false,
            }),
        );
        let (recovered, _) = sync_open_threads(&after_fail, source.clone(), &[], 2)
            .await
            .unwrap();
        assert!(!recovered.has_unverified_pr_checks());
        assert_eq!(
            recovered.threads[0].pull_requests[0].checks.as_deref(),
            Some("passing")
        );

        // Regression: an open PR without a repository (so `unique_prs` is empty)
        // must still be marked `checks_unverified` and never remain counted as failing.
        let mut no_repo_existing = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(100),
            threads: vec![sample_thread("t-norepo", "2026-12-17T12:00:00Z")],
        };
        no_repo_existing.threads[0].status = "completed".into();
        no_repo_existing.threads[0]
            .pull_requests
            .push(PullRequestInfo {
                number: 99,
                state: Some("open".into()),
                checks: Some("failing".into()),
                checks_unverified: false,
                repository: None,
                host: None,
            });
        let mut no_repo_listed = listed("t-norepo", "2026-12-17T12:00:00Z");
        no_repo_listed.status = "completed".into();
        no_repo_listed.pull_requests = Some(vec![PullRequestInfo {
            number: 99,
            state: Some("open".into()),
            checks: None,
            checks_unverified: false,
            repository: None,
            host: None,
        }]);
        let no_repo_source = Arc::new(FakeSource::new(vec![no_repo_listed], HashMap::new()));
        let (after_no_repo, stats) = sync_open_threads(&no_repo_existing, no_repo_source, &[], 2)
            .await
            .unwrap();
        assert_eq!(stats.pr_checks_refreshed, 0);
        assert!(after_no_repo.threads[0].pull_requests[0].checks_unverified);
        assert!(!after_no_repo.threads[0].pull_requests[0].has_failing_checks());
        assert!(after_no_repo.has_unverified_pr_checks());
        let no_repo_triage = after_no_repo.format_triage_for_locale_at(
            &TriageFilter::default(),
            &[],
            after_no_repo.synced_at_epoch_secs.unwrap() + 10,
            Locale::Nl,
        );
        assert!(
            no_repo_triage.contains("geen-live-ci")
                && !no_repo_triage.contains("pull_request_read"),
            "{no_repo_triage}"
        );

        // Regression: partial/incomplete passing checks must stay unverified.
        source.pr_statuses.lock().unwrap().insert(
            ("alex/t3-voice".into(), 42),
            Ok(PullRequestStatus {
                state: Some("open".into()),
                checks: Some("passing".into()),
                checks_incomplete: true,
            }),
        );
        let (partial, _) = sync_open_threads(&recovered, source, &[], 2).await.unwrap();
        assert!(partial.threads[0].pull_requests[0].checks_unverified);
        assert!(partial.has_unverified_pr_checks());

        // Regression: legacy v1 cache missing `checks_unverified` loads as unverified.
        let legacy_json = serde_json::json!({
            "version": CACHE_VERSION,
            "synced_at_epoch_secs": 1_700_000_000u64,
            "threads": [{
                "thread_id": "t-legacy",
                "title": "Legacy PR",
                "status": "completed",
                "updated_at": "2026-12-17T12:00:00Z",
                "pull_requests": [{
                    "number": 7,
                    "state": "open",
                    "checks": "failing",
                    "repository": "alex/t3-voice",
                    "host": "github.com"
                }]
            }]
        });
        let legacy: ThreadIndex = serde_json::from_value(legacy_json).unwrap();
        assert!(legacy.threads[0].pull_requests[0].checks_unverified);
        assert!(!legacy.threads[0].pull_requests[0].has_failing_checks());
        assert!(legacy.has_unverified_pr_checks());
        assert!(legacy.is_verified_github_pr("alex/t3-voice", 7));
        assert!(!legacy.is_verified_github_pr("alex/other", 7));

        // Regression: cross-host collision for the same (repo, number) must align
        // triage guidance with the fallback identity check (no pull_request_read recommendation).
        let mut gh_dup = sample_thread("t-gh-dup", "2026-12-17T12:00:00Z");
        gh_dup.pull_requests.push(PullRequestInfo {
            number: 42,
            state: Some("open".into()),
            checks: None,
            checks_unverified: true,
            repository: Some("acme/widget".into()),
            host: Some("github.com".into()),
        });
        let mut gl_dup = sample_thread("t-gl-dup", "2026-12-17T12:00:00Z");
        gl_dup.pull_requests.push(PullRequestInfo {
            number: 42,
            state: Some("open".into()),
            checks: None,
            checks_unverified: true,
            repository: Some("acme/widget".into()),
            host: Some("gitlab.com".into()),
        });
        let collided = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: vec![gh_dup, gl_dup],
        };
        assert!(!collided.is_verified_github_pr("acme/widget", 42));
        let collided_triage = collided.format_triage_for_locale_at(
            &TriageFilter::default(),
            &[],
            1_700_000_010,
            Locale::Nl,
        );
        assert!(
            !collided_triage.contains("pull_request_read")
                && collided_triage.contains("geen-live-ci"),
            "{collided_triage}"
        );

        // Mixed case: one eligible GitHub PR alongside a GitHub/GitLab collision.
        let mut eligible = sample_thread("t-gh-ok", "2026-12-17T12:01:00Z");
        eligible.pull_requests.push(PullRequestInfo {
            number: 10,
            state: Some("open".into()),
            checks: None,
            checks_unverified: true,
            repository: Some("alex/t3-voice".into()),
            host: Some("github.com".into()),
        });
        let mut mixed_threads = collided.threads;
        mixed_threads.push(eligible);
        let mixed = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: mixed_threads,
        };
        let mixed_triage = mixed.format_triage_for_locale_at(
            &TriageFilter::default(),
            &[],
            1_700_000_010,
            Locale::Nl,
        );
        let header = mixed_triage.lines().next().unwrap();
        assert!(
            header.contains("alleen PR's met checks:ongeverifieerd")
                && header.contains("geen-live-ci"),
            "{header}"
        );
        let ok_line = mixed_triage
            .lines()
            .find(|line| line.contains("id=t-gh-ok"))
            .unwrap();
        assert!(
            ok_line.contains("checks:ongeverifieerd,repo:alex/t3-voice")
                && !ok_line.contains("geen-live-ci"),
            "{ok_line}"
        );
        for collided_id in ["id=t-gh-dup", "id=t-gl-dup"] {
            let line = mixed_triage
                .lines()
                .find(|l| l.contains(collided_id))
                .unwrap();
            assert!(
                line.contains("checks:ongeverifieerd(geen-live-ci)"),
                "{line}"
            );
        }
    }

    #[test]
    fn triage_formatter_supports_filters_empty_index_cards_fallback_and_70_threads() {
        let unsynced = ThreadIndex::default();
        let empty_msg = unsynced.format_triage_for_locale_at(
            &TriageFilter::default(),
            &[],
            1_700_000_000,
            Locale::Nl,
        );
        assert!(
            empty_msg.contains("leeg") && empty_msg.contains("t3_thread_list"),
            "{empty_msg}"
        );

        let synced_empty = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: Vec::new(),
        };
        let synced_msg = synced_empty.format_triage_for_locale_at(
            &TriageFilter::default(),
            &[],
            1_700_000_030,
            Locale::Nl,
        );
        assert!(
            synced_msg.contains("0 open threads")
                && synced_msg.contains("zojuist")
                && !synced_msg.contains("VEROUDERD")
                && synced_msg.contains("t3_thread_list"),
            "{synced_msg}"
        );
        let stale_empty_msg = synced_empty.format_triage_for_locale_at(
            &TriageFilter::default(),
            &[],
            1_700_000_000 + 25 * 60,
            Locale::Nl,
        );
        assert!(
            stale_empty_msg.contains("VEROUDERD") && stale_empty_msg.contains("25 min geleden"),
            "{stale_empty_msg}"
        );

        let focus = vec!["T3 Voice".to_string()];
        let mut t1 = sample_thread("thr-wait", "2026-12-17T15:00:00Z");
        t1.project_id = Some("proj-voice".into());
        t1.project_name = Some("T3 Voice".into());
        t1.title = "Briefing API".into();
        t1.waiting_for_input = true;
        t1.pending_question = Some("Welke limiet?".into());
        attach_fresh_card(
            &mut t1,
            Some("Beantwoord vraag over limiet"),
            "Wacht op input",
            true,
            false,
        );

        let mut t2 = sample_thread("thr-broken", "2026-12-17T14:00:00Z");
        t2.project_id = Some("proj-shop".into());
        t2.project_name = Some("Webshop".into());
        t2.title = "Betaalroute".into();
        t2.status = "completed".into();
        t2.pull_requests.push(PullRequestInfo {
            number: 99,
            state: Some("open".into()),
            checks: Some("failing".into()),
            checks_unverified: false,
            repository: Some("alex/storefront".into()),
            host: None,
        });
        t2.last_message_snippet = Some("Test betaalroute faalt op timeout".into());

        let mut t3 = sample_thread("thr-focus", "2026-12-17T13:00:00Z");
        t3.project_id = Some("proj-voice".into());
        t3.project_name = Some("T3 Voice".into());
        t3.title = "Audio pipeline".into();
        t3.status = "running".into();

        let index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: vec![t3, t2, t1],
        };

        let all = index.format_triage_for_locale_at(
            &TriageFilter::default(),
            &focus,
            1_700_000_030,
            Locale::Nl,
        );
        assert!(
            all.contains("bijgewerkt: zojuist") && !all.contains("VEROUDERD"),
            "{all}"
        );
        let wait_pos = all.find("id=thr-wait").unwrap();
        let broken_pos = all.find("id=thr-broken").unwrap();
        let focus_pos = all.find("id=thr-focus").unwrap();
        assert!(wait_pos < broken_pos && broken_pos < focus_pos, "{all}");
        assert!(all.contains("doel: Doel") && all.contains("actie: Beantwoord vraag over limiet"));
        assert!(
            all.contains("PR#99(open,checks:failing)") && all.contains("Test betaalroute faalt")
        );

        // Stale triage flags staleness and advises live check via t3_thread_list.
        let stale_all = index.format_triage_for_locale_at(
            &TriageFilter::default(),
            &focus,
            1_700_000_000 + 30 * 60,
            Locale::Nl,
        );
        assert!(
            stale_all.contains("VEROUDERD")
                && stale_all.contains("30 min geleden")
                && stale_all.contains("t3_thread_list"),
            "{stale_all}"
        );

        // Oversized cached status / PR check strings must never blow past TRIAGE_MAX_CHARS.
        let mut huge = sample_thread("thr-huge", "2026-12-17T15:00:00Z");
        huge.status = "s".repeat(25_000);
        huge.pull_requests.push(PullRequestInfo {
            number: 1,
            state: Some("o".repeat(25_000)),
            checks: Some("c".repeat(25_000)),
            checks_unverified: false,
            repository: Some("alex/huge".into()),
            host: None,
        });
        let huge_index = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: vec![huge],
        };
        let huge_out = huge_index.format_triage_at(&TriageFilter::default(), &[], 1_700_000_010);
        assert!(
            huge_out.chars().count() <= TRIAGE_MAX_CHARS,
            "oversized row produced {} chars",
            huge_out.chars().count()
        );

        let by_cat = index.format_triage(
            &TriageFilter {
                tier: PriorityTier::parse_category("blocked"),
                ..TriageFilter::default()
            },
            &focus,
        );
        assert!(by_cat.contains("id=thr-broken"));
        assert!(!by_cat.contains("id=thr-wait"));

        let by_proj = index.format_triage(
            &TriageFilter {
                project_id: Some("proj-voice".into()),
                ..TriageFilter::default()
            },
            &focus,
        );
        assert!(by_proj.contains("id=thr-wait") && by_proj.contains("id=thr-focus"));
        assert!(!by_proj.contains("id=thr-broken"));

        let by_query = index.format_triage(
            &TriageFilter {
                query: Some("betaalroute".into()),
                ..TriageFilter::default()
            },
            &focus,
        );
        assert!(by_query.contains("id=thr-broken"));
        assert!(!by_query.contains("id=thr-wait"));

        let limited = index.format_triage_for_locale(
            &TriageFilter {
                limit: Some(1),
                ..TriageFilter::default()
            },
            &focus,
            Locale::Nl,
        );
        assert!(limited.contains("Getoond: 1 van 3") && limited.contains("id=thr-wait"));
        assert!(!limited.contains("id=thr-broken"));

        // 70-thread stress test must fit comfortably below RESULT_LIMIT (20,000 chars).
        let mut many = ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(100),
            threads: Vec::new(),
        };
        for i in 0..70 {
            let mut thread = sample_thread(
                &format!("thr-uuid-0000-0000-{i:04}"),
                &format!("2026-12-17T10:{:02}:00Z", i % 60),
            );
            thread.project_name = Some(format!("Project {:02}", i % 8));
            thread.title = format!("Implementeer uitgebreide functie nummer {i} voor spraak");
            if i % 5 == 0 {
                thread.waiting_for_input = true;
            }
            if i % 4 == 0 {
                thread.pull_requests.push(PullRequestInfo {
                    number: 100 + i as u64,
                    state: Some("open".into()),
                    checks: Some(if i % 8 == 0 { "failing" } else { "passing" }.into()),
                    checks_unverified: false,
                    repository: Some("alex/t3-voice".into()),
                    host: None,
                });
            }
            attach_fresh_card(
                &mut thread,
                if i % 3 == 0 {
                    Some("Controleer de wijzigingen en geef akkoord")
                } else {
                    None
                },
                "Bezig met implementatie en tests",
                i % 5 == 0,
                i % 7 == 0,
            );
            many.threads.push(thread);
        }
        let full_70 = many.format_triage_for_locale(&TriageFilter::default(), &focus, Locale::Nl);
        assert!(
            full_70.chars().count() <= TRIAGE_MAX_CHARS,
            "70-thread triage took {} chars (limit {TRIAGE_MAX_CHARS})",
            full_70.chars().count()
        );
        assert!(full_70.contains("70 open threads"));
        assert!(
            full_70.contains("Getoond: 70 van 70"),
            "all 70 threads should fit without truncation:\n{}",
            full_70.lines().next().unwrap_or("")
        );
    }

    #[test]
    fn all_twelve_locales_render_briefings_and_triage_within_budgets_and_preserve_user_content() {
        let ctx = "ctx-i18n";
        let (mut index, focus) = priority_fixture(ctx);
        // Inject a thread with literal placeholder syntax and no project to prove
        // single-pass rendering and localized `briefing.no_project`.
        let mut literal = sample_thread("t-literal", "2026-12-17T14:55:00Z");
        literal.project_id = None;
        literal.project_name = None;
        literal.title = "Keep {title} and {owner} intact".into();
        literal.status = "waiting".into();
        literal.waiting_for_input = true;
        literal.pending_question = Some("Confirm {status} token?".into());
        literal.pull_requests.push(PullRequestInfo {
            number: 42,
            state: Some("open".into()),
            checks: None,
            checks_unverified: true,
            repository: Some("alex/t3-voice".into()),
            host: Some("github.com".into()),
        });
        let fp = literal.summary_fingerprint();
        literal.card = Some(Card {
            goal: "Keep {owner} safe".into(),
            state: "Waiting on {title}".into(),
            action_for_owner: Some("Reply to {owner} question".into()),
            waiting_for_answer: true,
            ready_for_review_or_settle: false,
            urgency: Urgency::High,
            reason: "Literal {title} check".into(),
            summarized_updated_at: literal.updated_at.clone(),
            summarized_fingerprint: Some(fp),
            summarized_context: Some(ctx.into()),
            language: None,
        });
        index.threads.push(literal);
        let now = 1_700_000_030;

        for locale in Locale::ALL {
            let plain = index.format_live_briefing_for_locale_and_context_at(
                locale,
                &focus,
                Some("Q4: T3 Voice"),
                None,
                LIVE_BRIEFING_MAX_CHARS,
                now,
            );
            assert!(
                !plain.is_empty(),
                "empty plain briefing for {}",
                locale.code()
            );
            assert!(
                plain.chars().count() <= LIVE_BRIEFING_MAX_CHARS
                    && briefing_weight(&plain) <= LIVE_BRIEFING_MAX_WEIGHT
                    && plain.len() <= 500,
                "plain briefing exceeded budget for {} (chars={}, bytes={}, weight={}):\n{plain}",
                locale.code(),
                plain.chars().count(),
                plain.len(),
                briefing_weight(&plain)
            );
            assert!(
                !plain.contains('—'),
                "em dash in {} plain briefing:\n{plain}",
                locale.code()
            );

            let stale = index.format_live_briefing_for_locale_and_context_at(
                locale,
                &focus,
                None,
                None,
                LIVE_BRIEFING_MAX_CHARS,
                1_700_000_000 + INDEX_STALE_AFTER_SECS + 60,
            );
            assert!(
                stale.chars().count() <= LIVE_BRIEFING_MAX_CHARS && stale.len() <= 500,
                "stale briefing exceeded budget for {} (bytes={}):\n{stale}",
                locale.code(),
                stale.len()
            );

            let triage =
                index.format_triage_for_locale_at(&TriageFilter::default(), &focus, now, locale);
            assert!(
                triage.chars().count() <= TRIAGE_MAX_CHARS,
                "triage exceeded limit for {}",
                locale.code()
            );
            assert!(
                triage.contains("id=t-literal")
                    && triage.contains("Keep {title} and {owner} intact")
                    && triage.contains("Reply to {owner} question")
                    && triage.contains("PR#42")
                    && triage.contains("pull_request_read"),
                "technical tokens or literal user content corrupted in {}:\n{triage}",
                locale.code()
            );
        }

        // Complete digest form also fits budget across all 12 locales.
        let (mut complete_index, complete_focus) = priority_fixture(ctx);
        complete_index.refresh_priorities(&complete_focus, Some(ctx));
        for locale in Locale::ALL {
            let complete = complete_index.format_live_briefing_for_locale_and_context_at(
                locale,
                &complete_focus,
                Some("Q4: T3 Voice"),
                Some(ctx),
                LIVE_BRIEFING_MAX_CHARS,
                now,
            );
            assert!(
                complete.chars().count() <= LIVE_BRIEFING_MAX_CHARS
                    && briefing_weight(&complete) <= LIVE_BRIEFING_MAX_WEIGHT
                    && complete.len() <= 500,
                "complete briefing exceeded budget for {} (chars={}, bytes={}, weight={}):\n{complete}",
                locale.code(),
                complete.chars().count(),
                complete.len(),
                briefing_weight(&complete)
            );
            assert!(
                !complete.contains('—'),
                "em dash in {} complete briefing:\n{complete}",
                locale.code()
            );
        }
    }
}
