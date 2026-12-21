//! T3 Code MCP client (Streamable HTTP + OAuth) and [`T3Host`], which offers its
//! tools to the delegated model and executes the calls.

mod client;
pub mod core_api;
mod follow;
mod host;
pub mod index;
mod mcp;
mod oauth;
mod speech;

pub use client::{DEFAULT_ENDPOINT, T3Client, T3Config};
pub use host::{HostPolicy, MutationHook, T3Host, TRIAGE_TOOL, TriageContextResolver, VOICE_TOOLS};
pub use index::{
    CACHE_ENV, CACHE_VERSION, Card, DEFAULT_READ_CONCURRENCY, DEFAULT_SUMMARY_CONCURRENCY,
    INDEX_STALE_AFTER_SECS, IndexSource, IndexStore, IndexedThread, LIVE_BRIEFING_MAX_CHARS,
    ListedThread, MAX_SNIPPET_CHARS, PRIORITY_TOP_N, PriorityDigest, PriorityTier, ProjectCount,
    PullRequestInfo, PullRequestStatus, SummaryStats, SyncStats, TRIAGE_MAX_CHARS, ThreadIndex,
    ThreadSnippet, TriageFilter, Urgency, collect_stale_cards, collect_stale_cards_for_context,
    collect_stale_cards_for_context_pausable, priority_band_code, priority_tier, sort_threads,
    summarize_stale_cards, summary_context_key, sync_open_threads,
};
