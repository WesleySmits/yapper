//! Pure comparison of Voice's own priority ranking with Core's overview.
//!
//! Inputs and results carry thread ids, category codes and revisions only:
//! never titles, summaries or message text.

use super::client::CoreError;
use super::wire::{Coverage, Overview, SelectionScope, SourceState};
use std::collections::{HashMap, HashSet};

/// How many leading threads count as "the top five".
pub const TOP_N: usize = 5;

/// One thread in Voice's ranking, in Voice's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceEntry {
    pub thread_id: String,
    /// Core's code for Voice's rank band, e.g. `waiting-for-answer`.
    pub category: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VoiceRanking {
    pub entries: Vec<VoiceEntry>,
    /// False when Voice's index is known to predate a change (a mutation
    /// during a call, before Voice re-read its index).
    pub fresh: bool,
}

/// What the Core answer must match to be comparable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Expectation {
    /// The machine Voice's index covers. `None`: Core must cover one machine.
    pub environment_id: Option<String>,
    pub revision: RevisionPin,
}

/// Core revisions are compared for equality only (decision 0008).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RevisionPin {
    #[default]
    Any,
    /// Core must answer at exactly this revision.
    Equal(u64),
    /// Core must have moved on from this revision (a change happened since).
    ChangedFrom(u64),
}

/// What Core answered, or why it did not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreAnswer {
    Overview(Overview),
    Failed(CoreError),
    CredentialNotConfigured,
    CredentialUnavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShadowOutcome {
    Equal {
        revision: u64,
        compared: usize,
    },
    Differing {
        revision: u64,
        differences: Differences,
    },
    NotComparable(NotComparable),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotComparable {
    CoreUnavailable(CoreError),
    CredentialNotConfigured,
    CredentialUnavailable,
    RevisionMismatch {
        expected: u64,
        actual: u64,
    },
    RevisionUnchanged {
        revision: u64,
    },
    Selection(SelectionMismatch),
    /// A Core source is not online or not completely read.
    CoreStale {
        revision: u64,
    },
    /// Voice's own index is known to be older than the latest change, or a
    /// change landed while the comparison ran. `None`: Core did not answer.
    VoiceStale {
        revision: Option<u64>,
    },
    /// Voice has no usable index snapshot (missing, corrupt, incompatible,
    /// unreadable or never synced); nothing was sent to Core.
    VoiceUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionMismatch {
    /// Core did not answer with `projects=all`.
    Scope,
    /// Core covers another machine than Voice's index, or does not report
    /// the named machine as a source at all.
    Environment,
    /// No machine was named and Core covers more than one.
    MultipleEnvironments,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Differences {
    /// In Voice's ranking, not in Core's (Voice order).
    pub only_voice: Vec<String>,
    /// In Core's ranking, not in Voice's (Core order).
    pub only_core: Vec<String>,
    /// The threads both rank stand in a different relative order.
    pub order: bool,
    /// Threads both rank, with a different category (Voice order).
    pub categories: Vec<CategoryDifference>,
    /// Set when the first five thread ids (in order) differ.
    pub top_five: Option<TopFiveDifference>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CategoryDifference {
    pub thread_id: String,
    pub voice: String,
    pub core: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopFiveDifference {
    pub voice: Vec<String>,
    pub core: Vec<String>,
}

impl Differences {
    fn is_empty(&self) -> bool {
        self.only_voice.is_empty()
            && self.only_core.is_empty()
            && !self.order
            && self.categories.is_empty()
            && self.top_five.is_none()
    }
}

pub fn compare(voice: &VoiceRanking, core: &CoreAnswer, expect: &Expectation) -> ShadowOutcome {
    let overview = match core {
        CoreAnswer::Overview(overview) => overview,
        CoreAnswer::Failed(error) => {
            return ShadowOutcome::NotComparable(NotComparable::CoreUnavailable(error.clone()));
        }
        CoreAnswer::CredentialNotConfigured => {
            return ShadowOutcome::NotComparable(NotComparable::CredentialNotConfigured);
        }
        CoreAnswer::CredentialUnavailable => {
            return ShadowOutcome::NotComparable(NotComparable::CredentialUnavailable);
        }
    };
    // The selection first: an unchanged revision must not hide that Core
    // answered for another machine or scope.
    if let Some(mismatch) = selection_mismatch(overview, expect.environment_id.as_deref()) {
        return ShadowOutcome::NotComparable(NotComparable::Selection(mismatch));
    }
    let revision = overview.revision;
    match expect.revision {
        RevisionPin::Equal(expected) if expected != revision => {
            return ShadowOutcome::NotComparable(NotComparable::RevisionMismatch {
                expected,
                actual: revision,
            });
        }
        RevisionPin::ChangedFrom(before) if before == revision => {
            return ShadowOutcome::NotComparable(NotComparable::RevisionUnchanged { revision });
        }
        _ => {}
    }
    let core_complete = !overview.sources.is_empty()
        && overview
            .sources
            .iter()
            .all(|s| s.state == SourceState::Online && s.coverage == Coverage::Complete);
    if !core_complete {
        return ShadowOutcome::NotComparable(NotComparable::CoreStale { revision });
    }
    if !voice.fresh {
        return ShadowOutcome::NotComparable(NotComparable::VoiceStale {
            revision: Some(revision),
        });
    }

    let differences = differences(voice, overview);
    if differences.is_empty() {
        ShadowOutcome::Equal {
            revision,
            compared: voice.entries.len(),
        }
    } else {
        ShadowOutcome::Differing {
            revision,
            differences,
        }
    }
}

fn selection_mismatch(overview: &Overview, environment: Option<&str>) -> Option<SelectionMismatch> {
    if overview.selection.scope != SelectionScope::All {
        return Some(SelectionMismatch::Scope);
    }
    let environments: HashSet<&str> = overview
        .sources
        .iter()
        .map(|s| s.environment_id.as_str())
        .chain(
            overview
                .priorities
                .iter()
                .map(|p| p.environment_id.as_str()),
        )
        .collect();
    match environment {
        // Core must report the named machine as a source, and nothing else.
        Some(expected)
            if environments.iter().any(|e| *e != expected)
                || !overview
                    .sources
                    .iter()
                    .any(|s| s.environment_id == expected) =>
        {
            Some(SelectionMismatch::Environment)
        }
        None if environments.len() > 1 => Some(SelectionMismatch::MultipleEnvironments),
        _ => None,
    }
}

fn differences(voice: &VoiceRanking, overview: &Overview) -> Differences {
    let core_category: HashMap<&str, &str> = overview
        .priorities
        .iter()
        .map(|p| (p.thread_id.as_str(), p.category.as_str()))
        .collect();
    let voice_ids: HashSet<&str> = voice.entries.iter().map(|e| e.thread_id.as_str()).collect();

    let only_voice = voice
        .entries
        .iter()
        .filter(|e| !core_category.contains_key(e.thread_id.as_str()))
        .map(|e| e.thread_id.clone())
        .collect();
    let only_core = overview
        .priorities
        .iter()
        .filter(|p| !voice_ids.contains(p.thread_id.as_str()))
        .map(|p| p.thread_id.clone())
        .collect();
    let voice_common = voice
        .entries
        .iter()
        .map(|e| e.thread_id.as_str())
        .filter(|id| core_category.contains_key(id));
    let core_common = overview
        .priorities
        .iter()
        .map(|p| p.thread_id.as_str())
        .filter(|id| voice_ids.contains(id));
    let order = !voice_common.eq(core_common);
    let categories = voice
        .entries
        .iter()
        .filter_map(|e| {
            let core = *core_category.get(e.thread_id.as_str())?;
            (core != e.category).then(|| CategoryDifference {
                thread_id: e.thread_id.clone(),
                voice: e.category.clone(),
                core: core.to_owned(),
            })
        })
        .collect();
    let voice_top: Vec<&str> = voice
        .entries
        .iter()
        .take(TOP_N)
        .map(|e| e.thread_id.as_str())
        .collect();
    let core_top = overview.top(TOP_N);
    let top_five = (voice_top != core_top).then(|| TopFiveDifference {
        voice: voice_top.iter().map(|s| (*s).to_owned()).collect(),
        core: core_top.iter().map(|s| (*s).to_owned()).collect(),
    });

    Differences {
        only_voice,
        only_core,
        order,
        categories,
        top_five,
    }
}

impl ShadowOutcome {
    /// The Core revision this outcome saw, when Core answered.
    pub fn core_revision(&self) -> Option<u64> {
        match self {
            Self::Equal { revision, .. }
            | Self::Differing { revision, .. }
            | Self::NotComparable(
                NotComparable::RevisionMismatch {
                    actual: revision, ..
                }
                | NotComparable::RevisionUnchanged { revision }
                | NotComparable::CoreStale { revision },
            ) => Some(*revision),
            Self::NotComparable(NotComparable::VoiceStale { revision }) => *revision,
            Self::NotComparable(_) => None,
        }
    }

    /// One log-safe line: kinds and counts only, no ids.
    pub fn log_line(&self) -> String {
        match self {
            Self::Equal { revision, compared } => {
                format!("equal revision={revision} compared={compared}")
            }
            Self::Differing {
                revision,
                differences: d,
            } => format!(
                "differing revision={revision} only_voice={} only_core={} order={} categories={} top_five={}",
                d.only_voice.len(),
                d.only_core.len(),
                d.order,
                d.categories.len(),
                d.top_five.is_some(),
            ),
            Self::NotComparable(reason) => format!("not-comparable reason={}", reason.kind()),
        }
    }
}

impl NotComparable {
    pub fn kind(&self) -> String {
        match self {
            Self::CoreUnavailable(CoreError::Status { status, .. }) => {
                format!("core-status-{status}")
            }
            Self::CoreUnavailable(error) => format!("core-{}", error.kind()),
            Self::CredentialNotConfigured => "credential-not-configured".into(),
            Self::CredentialUnavailable => "credential-unavailable".into(),
            Self::RevisionMismatch { .. } => "revision-mismatch".into(),
            Self::RevisionUnchanged { .. } => "revision-unchanged".into(),
            Self::Selection(SelectionMismatch::Scope) => "selection-scope".into(),
            Self::Selection(SelectionMismatch::Environment) => "selection-environment".into(),
            Self::Selection(SelectionMismatch::MultipleEnvironments) => {
                "selection-multiple-environments".into()
            }
            Self::CoreStale { .. } => "core-stale".into(),
            Self::VoiceStale { .. } => "voice-stale".into(),
            Self::VoiceUnavailable => "voice-unavailable".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_api::wire::{Priority, Selection, Source};

    fn voice(entries: &[(&str, &str)]) -> VoiceRanking {
        VoiceRanking {
            entries: entries
                .iter()
                .map(|(id, category)| VoiceEntry {
                    thread_id: (*id).into(),
                    category: (*category).into(),
                })
                .collect(),
            fresh: true,
        }
    }

    fn core(revision: u64, entries: &[(&str, &str)]) -> CoreAnswer {
        CoreAnswer::Overview(Overview {
            revision,
            sources: vec![Source {
                environment_id: "mac".into(),
                state: SourceState::Online,
                coverage: Coverage::Complete,
            }],
            selection: Selection {
                scope: SelectionScope::All,
                project_keys: Vec::new(),
            },
            priorities: entries
                .iter()
                .enumerate()
                .map(|(i, (id, category))| Priority {
                    rank: i as u64 + 1,
                    environment_id: "mac".into(),
                    thread_id: (*id).into(),
                    project_key: None,
                    category: (*category).into(),
                })
                .collect(),
        })
    }

    const SEVEN: [(&str, &str); 7] = [
        ("t1", "urgent-or-waiting-for-input"),
        ("t2", "waiting-for-answer"),
        ("t3", "blocked"),
        ("t4", "review-or-action"),
        ("t5", "focus-open"),
        ("t6", "open"),
        ("t7", "done-no-action"),
    ];

    fn differing(outcome: ShadowOutcome) -> Differences {
        match outcome {
            ShadowOutcome::Differing { differences, .. } => differences,
            other => panic!("expected differing, got {other:?}"),
        }
    }

    #[test]
    fn equal_rankings_are_equal() {
        let outcome = compare(&voice(&SEVEN), &core(9, &SEVEN), &Expectation::default());
        assert_eq!(
            outcome,
            ShadowOutcome::Equal {
                revision: 9,
                compared: 7
            }
        );
        assert_eq!(outcome.log_line(), "equal revision=9 compared=7");
    }

    #[test]
    fn empty_rankings_are_equal() {
        let outcome = compare(&voice(&[]), &core(1, &[]), &Expectation::default());
        assert_eq!(
            outcome,
            ShadowOutcome::Equal {
                revision: 1,
                compared: 0
            }
        );
    }

    #[test]
    fn order_difference_below_the_top_five() {
        let mut swapped = SEVEN;
        swapped.swap(5, 6);
        let d = differing(compare(
            &voice(&SEVEN),
            &core(1, &swapped),
            &Expectation::default(),
        ));
        assert!(d.order);
        assert!(d.top_five.is_none());
        assert!(d.categories.is_empty() && d.only_voice.is_empty() && d.only_core.is_empty());
    }

    #[test]
    fn top_five_difference_names_both_lists() {
        let mut swapped = SEVEN;
        swapped.swap(0, 1);
        let d = differing(compare(
            &voice(&SEVEN),
            &core(1, &swapped),
            &Expectation::default(),
        ));
        assert!(d.order);
        assert_eq!(
            d.top_five,
            Some(TopFiveDifference {
                voice: vec![
                    "t1".into(),
                    "t2".into(),
                    "t3".into(),
                    "t4".into(),
                    "t5".into()
                ],
                core: vec![
                    "t2".into(),
                    "t1".into(),
                    "t3".into(),
                    "t4".into(),
                    "t5".into()
                ],
            })
        );
    }

    #[test]
    fn category_difference_with_same_order() {
        let mut recategorised = SEVEN;
        recategorised[2].1 = "open";
        let d = differing(compare(
            &voice(&SEVEN),
            &core(1, &recategorised),
            &Expectation::default(),
        ));
        assert!(!d.order && d.top_five.is_none());
        assert_eq!(
            d.categories,
            vec![CategoryDifference {
                thread_id: "t3".into(),
                voice: "blocked".into(),
                core: "open".into(),
            }]
        );
    }

    #[test]
    fn membership_difference_lists_ids_on_each_side() {
        let mut other = SEVEN.to_vec();
        other[6] = ("t8", "done-no-action");
        let d = differing(compare(
            &voice(&SEVEN),
            &core(1, &other),
            &Expectation::default(),
        ));
        assert_eq!(d.only_voice, vec!["t7".to_owned()]);
        assert_eq!(d.only_core, vec!["t8".to_owned()]);
        assert!(!d.order, "the shared threads keep their order");
        assert!(d.top_five.is_none());
    }

    #[test]
    fn different_revision_is_not_comparable() {
        let expect = Expectation {
            revision: RevisionPin::Equal(8),
            ..Expectation::default()
        };
        assert_eq!(
            compare(&voice(&SEVEN), &core(9, &SEVEN), &expect),
            ShadowOutcome::NotComparable(NotComparable::RevisionMismatch {
                expected: 8,
                actual: 9
            })
        );
        let unchanged = Expectation {
            revision: RevisionPin::ChangedFrom(9),
            ..Expectation::default()
        };
        assert_eq!(
            compare(&voice(&SEVEN), &core(9, &SEVEN), &unchanged),
            ShadowOutcome::NotComparable(NotComparable::RevisionUnchanged { revision: 9 })
        );
        let moved = Expectation {
            revision: RevisionPin::ChangedFrom(8),
            ..Expectation::default()
        };
        assert!(matches!(
            compare(&voice(&SEVEN), &core(9, &SEVEN), &moved),
            ShadowOutcome::Equal { .. }
        ));
    }

    #[test]
    fn a_wrong_machine_is_reported_before_an_unchanged_revision() {
        let wrong_machine_unchanged = Expectation {
            environment_id: Some("other".into()),
            revision: RevisionPin::ChangedFrom(9),
        };
        assert_eq!(
            compare(&voice(&SEVEN), &core(9, &SEVEN), &wrong_machine_unchanged),
            ShadowOutcome::NotComparable(NotComparable::Selection(SelectionMismatch::Environment))
        );
        let wrong_machine_mismatch = Expectation {
            environment_id: Some("other".into()),
            revision: RevisionPin::Equal(8),
        };
        assert_eq!(
            compare(&voice(&SEVEN), &core(9, &SEVEN), &wrong_machine_mismatch),
            ShadowOutcome::NotComparable(NotComparable::Selection(SelectionMismatch::Environment))
        );
        let right_machine_unchanged = Expectation {
            environment_id: Some("mac".into()),
            revision: RevisionPin::ChangedFrom(9),
        };
        assert_eq!(
            compare(&voice(&SEVEN), &core(9, &SEVEN), &right_machine_unchanged),
            ShadowOutcome::NotComparable(NotComparable::RevisionUnchanged { revision: 9 })
        );
    }

    #[test]
    fn different_selection_is_not_comparable() {
        let CoreAnswer::Overview(mut overview) = core(1, &SEVEN) else {
            unreachable!()
        };
        let other_machine = Expectation {
            environment_id: Some("other".into()),
            ..Expectation::default()
        };
        assert_eq!(
            compare(
                &voice(&SEVEN),
                &CoreAnswer::Overview(overview.clone()),
                &other_machine
            ),
            ShadowOutcome::NotComparable(NotComparable::Selection(SelectionMismatch::Environment))
        );
        overview.sources.push(Source {
            environment_id: "laptop".into(),
            state: SourceState::Online,
            coverage: Coverage::Complete,
        });
        assert_eq!(
            compare(
                &voice(&SEVEN),
                &CoreAnswer::Overview(overview.clone()),
                &Expectation::default()
            ),
            ShadowOutcome::NotComparable(NotComparable::Selection(
                SelectionMismatch::MultipleEnvironments
            ))
        );
        overview.sources.pop();
        overview.selection.scope = SelectionScope::Focus;
        assert_eq!(
            compare(
                &voice(&SEVEN),
                &CoreAnswer::Overview(overview),
                &Expectation::default()
            ),
            ShadowOutcome::NotComparable(NotComparable::Selection(SelectionMismatch::Scope))
        );
    }

    #[test]
    fn a_named_machine_core_does_not_report_is_an_environment_mismatch() {
        let CoreAnswer::Overview(mut overview) = core(1, &[]) else {
            unreachable!()
        };
        overview.sources.clear();
        let mac = Expectation {
            environment_id: Some("mac".into()),
            ..Expectation::default()
        };
        let outcome = compare(&voice(&[]), &CoreAnswer::Overview(overview.clone()), &mac);
        assert_eq!(
            outcome,
            ShadowOutcome::NotComparable(NotComparable::Selection(SelectionMismatch::Environment))
        );
        assert_eq!(
            outcome.log_line(),
            "not-comparable reason=selection-environment"
        );
        // Without a named machine an empty Core is not complete: core-stale.
        assert_eq!(
            compare(
                &voice(&[]),
                &CoreAnswer::Overview(overview),
                &Expectation::default()
            ),
            ShadowOutcome::NotComparable(NotComparable::CoreStale { revision: 1 })
        );
    }

    #[test]
    fn stale_core_or_voice_is_not_comparable() {
        let CoreAnswer::Overview(mut overview) = core(4, &SEVEN) else {
            unreachable!()
        };
        overview.sources[0].coverage = Coverage::Partial;
        assert_eq!(
            compare(
                &voice(&SEVEN),
                &CoreAnswer::Overview(overview.clone()),
                &Expectation::default()
            ),
            ShadowOutcome::NotComparable(NotComparable::CoreStale { revision: 4 })
        );
        overview.sources[0].coverage = Coverage::Complete;
        overview.sources[0].state = SourceState::Offline;
        assert!(matches!(
            compare(
                &voice(&SEVEN),
                &CoreAnswer::Overview(overview),
                &Expectation::default()
            ),
            ShadowOutcome::NotComparable(NotComparable::CoreStale { .. })
        ));
        let mut stale_voice = voice(&SEVEN);
        stale_voice.fresh = false;
        assert_eq!(
            compare(&stale_voice, &core(4, &SEVEN), &Expectation::default()),
            ShadowOutcome::NotComparable(NotComparable::VoiceStale { revision: Some(4) })
        );
    }

    #[test]
    fn core_failures_are_not_comparable_with_a_reason() {
        let outcome = compare(
            &voice(&SEVEN),
            &CoreAnswer::Failed(CoreError::ConnectionRefused),
            &Expectation::default(),
        );
        assert_eq!(
            outcome.log_line(),
            "not-comparable reason=core-connection-refused"
        );
        let status = compare(
            &voice(&SEVEN),
            &CoreAnswer::Failed(CoreError::Status {
                status: 503,
                code: Some("shutting-down".into()),
            }),
            &Expectation::default(),
        );
        assert_eq!(status.log_line(), "not-comparable reason=core-status-503");
        assert_eq!(
            compare(
                &voice(&SEVEN),
                &CoreAnswer::CredentialNotConfigured,
                &Expectation::default()
            ),
            ShadowOutcome::NotComparable(NotComparable::CredentialNotConfigured)
        );
    }
}
