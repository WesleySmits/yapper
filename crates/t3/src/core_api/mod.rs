//! Read-only Core access for shadow comparisons and opt-in thread summaries.

mod client;
mod compare;
mod digests;
mod wire;

#[cfg(test)]
mod tests;

pub use client::{
    BaseUrlError, CoreBaseUrl, CoreClient, CoreClientConfig, CoreCredential, CoreCredentialSource,
    CoreError, CredentialLookup, DEFAULT_CONNECT_TIMEOUT, DEFAULT_CORE_URL, DEFAULT_MAX_BODY,
    DEFAULT_TOTAL_TIMEOUT, OverviewQuery, StoredCoreCredential,
};
pub use compare::{
    CategoryDifference, CoreAnswer, Differences, Expectation, NotComparable, RevisionPin,
    SelectionMismatch, ShadowOutcome, TOP_N, TopFiveDifference, VoiceEntry, VoiceRanking, compare,
};
pub use digests::CoreDigestsResult;
pub use wire::{Coverage, Overview, Priority, Selection, SelectionScope, Source, SourceState};

use crate::index::{ThreadIndex, priority_band_code};
use std::sync::Arc;

/// Voice's ranking of `index` as ids and Core category codes, in Voice's order.
pub fn voice_ranking(index: &ThreadIndex, focus_projects: &[String], fresh: bool) -> VoiceRanking {
    VoiceRanking {
        entries: index
            .sorted(focus_projects)
            .into_iter()
            .map(|thread| VoiceEntry {
                thread_id: thread.thread_id.clone(),
                category: priority_band_code(thread, focus_projects).into(),
            })
            .collect(),
        fresh,
    }
}

/// Reads Core's overview and compares it. Never fails: every problem becomes
/// [`ShadowOutcome::NotComparable`] with a reason.
pub struct CoreShadow {
    client: CoreClient,
    credentials: Arc<dyn CoreCredentialSource>,
    query: OverviewQuery,
}

impl CoreShadow {
    pub fn new(
        client: CoreClient,
        credentials: Arc<dyn CoreCredentialSource>,
        query: OverviewQuery,
    ) -> Self {
        Self {
            client,
            credentials,
            query,
        }
    }

    /// Core's answer for this client's selection.
    pub async fn read(&self) -> CoreAnswer {
        let source = self.credentials.clone();
        let lookup = tokio::task::spawn_blocking(move || source.credential())
            .await
            .unwrap_or(CredentialLookup::Unavailable);
        let credential = match lookup {
            CredentialLookup::Found(credential) => credential,
            CredentialLookup::NotConfigured => return CoreAnswer::CredentialNotConfigured,
            CredentialLookup::Unavailable => return CoreAnswer::CredentialUnavailable,
        };
        match self.client.overview(&credential, &self.query).await {
            Ok(overview) => CoreAnswer::Overview(overview),
            Err(error) => CoreAnswer::Failed(error),
        }
    }

    pub async fn run(&self, voice: &VoiceRanking, revision: RevisionPin) -> ShadowOutcome {
        let answer = self.read().await;
        compare(
            voice,
            &answer,
            &Expectation {
                environment_id: self.query.environment_id.clone(),
                revision,
            },
        )
    }
}
