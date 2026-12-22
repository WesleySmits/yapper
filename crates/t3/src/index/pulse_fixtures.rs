//! Golden-fixture test pinning the priority ranking ("pulse") to the committed
//! reference files under `fixtures/pulse/v1/`, so ports of the ranking can
//! prove parity against the real Rust behaviour.
//!
//! Every `<case>.input.json` is run through the production ranking
//! ([`sort_threads`], [`rank_band`], [`priority_tier`] and their helpers); the
//! result must match `<case>.expected.json` byte for byte, and `SHA256SUMS`
//! must match every fixture JSON file.
//!
//! Regenerate after an intentional ranking change with:
//!
//! ```sh
//! UPDATE_PULSE_FIXTURES=1 cargo test -p t3voice-t3 --locked pulse_fixtures
//! ```

use super::*;
use std::collections::BTreeSet;
use std::fmt::Write as _;

const UPDATE_ENV: &str = "UPDATE_PULSE_FIXTURES";
const SCHEMA: &str = "t3voice.pulse.v1";
/// Placeholder fingerprint that can never equal a real 32-hex-digit fingerprint.
const STALE_FINGERPRINT: &str = "stale-fixture-fingerprint";

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/pulse/v1")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseInput {
    schema: String,
    case: String,
    description: String,
    /// Wall-clock instant of the snapshot. Recorded for ports; the ranking
    /// itself reads no clock.
    now: String,
    focus_projects: Vec<String>,
    threads: Vec<ThreadInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadInput {
    thread_id: String,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    project_name: Option<String>,
    title: String,
    status: String,
    updated_at: String,
    #[serde(default)]
    waiting_for_input: bool,
    #[serde(default)]
    pending_question: Option<String>,
    #[serde(default)]
    latest_run_status: Option<String>,
    #[serde(default)]
    pull_requests: Vec<PullRequestInput>,
    #[serde(default)]
    card: Option<CardInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PullRequestInput {
    number: u64,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    checks: Option<String>,
    checks_unverified: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CardInput {
    urgency: Urgency,
    #[serde(default)]
    action_for_owner: Option<String>,
    #[serde(default)]
    waiting_for_answer: bool,
    #[serde(default)]
    ready_for_review_or_settle: bool,
    summarized_updated_at: String,
    /// Abstracts the SHA-256 summary fingerprint: `true` stores the thread's
    /// current fingerprint on the card, `false` stores one that never matches.
    fingerprint_matches: bool,
}

impl ThreadInput {
    fn into_indexed(self) -> IndexedThread {
        let mut thread = IndexedThread {
            pinned: None,
            thread_id: self.thread_id,
            project_id: self.project_id,
            project_name: self.project_name,
            title: self.title,
            status: self.status,
            updated_at: self.updated_at.clone(),
            last_read_updated_at: Some(self.updated_at),
            waiting_for_input: self.waiting_for_input,
            pending_question: self.pending_question,
            latest_run_status: self.latest_run_status,
            pull_requests: self
                .pull_requests
                .into_iter()
                .map(|pr| PullRequestInfo {
                    number: pr.number,
                    state: pr.state,
                    checks: pr.checks,
                    checks_unverified: pr.checks_unverified,
                    repository: None,
                    host: None,
                })
                .collect(),
            last_message_snippet: None,
            card: None,
        };
        if let Some(card) = self.card {
            let fingerprint = if card.fingerprint_matches {
                thread.summary_fingerprint()
            } else {
                STALE_FINGERPRINT.to_string()
            };
            thread.card = Some(Card {
                goal: "Synthetic goal".into(),
                state: "Synthetic state".into(),
                action_for_owner: card.action_for_owner,
                waiting_for_answer: card.waiting_for_answer,
                ready_for_review_or_settle: card.ready_for_review_or_settle,
                urgency: card.urgency,
                reason: "Synthetic reason".into(),
                summarized_updated_at: card.summarized_updated_at,
                summarized_fingerprint: Some(fingerprint),
                summarized_context: None,
                language: None,
            });
        }
        thread
    }
}

#[derive(Serialize)]
struct CaseExpected {
    schema: &'static str,
    case: String,
    now: String,
    focus_projects: Vec<String>,
    top_n: usize,
    order: Vec<String>,
    top_five: Vec<String>,
    threads: Vec<ThreadExpected>,
}

#[derive(Serialize)]
struct ThreadExpected {
    position: usize,
    thread_id: String,
    band: u8,
    band_slug: &'static str,
    tier: u8,
    tier_slug: &'static str,
    in_top_five: bool,
    signals: Signals,
}

/// Every intermediate predicate the ranking reads, in sort-key order first.
#[derive(Serialize)]
struct Signals {
    urgency_rank: u8,
    is_focus_project: bool,
    has_action_for_owner: bool,
    updated_at: String,
    card_fresh: bool,
    effective_urgency: Option<&'static str>,
    has_live_input_request: bool,
    card_waiting_for_answer: bool,
    card_ready_for_review_or_settle: bool,
    is_waiting_category: bool,
    is_blocked_or_broken: bool,
    is_review_category: bool,
    is_ready_for_review_or_merge: bool,
    is_low_done_without_action: bool,
    is_finished_status: bool,
    is_active_status: bool,
    has_open_pr: bool,
    has_failing_pr_checks: bool,
}

fn band_slug(band: RankBand) -> &'static str {
    match band {
        RankBand::UrgentOrLiveInput => "urgent_or_live_input",
        RankBand::WaitingAnswerMedium => "waiting_answer_medium",
        RankBand::BlockedBusinessOrFocus => "blocked_business_or_focus",
        RankBand::ReviewOrAction => "review_or_action",
        RankBand::FocusOpen => "focus_open",
        RankBand::OtherOpen => "other_open",
        RankBand::CompletedLowNoAction => "completed_low_no_action",
    }
}

fn expected_for(input: CaseInput) -> CaseExpected {
    assert_eq!(input.schema, SCHEMA, "case {}: wrong schema", input.case);
    assert!(
        !input.description.trim().is_empty() && !input.now.trim().is_empty(),
        "case {}: description and now are required",
        input.case
    );
    let focus = input.focus_projects;
    let mut threads: Vec<IndexedThread> = input
        .threads
        .into_iter()
        .map(ThreadInput::into_indexed)
        .collect();
    sort_threads(&mut threads, &focus);

    let order: Vec<String> = threads.iter().map(|t| t.thread_id.clone()).collect();
    let top_five: Vec<String> = order.iter().take(PRIORITY_TOP_N).cloned().collect();
    let rows = threads
        .iter()
        .enumerate()
        .map(|(i, thread)| {
            let band = rank_band(thread, &focus);
            let tier = priority_tier(thread, &focus);
            let has_action = has_action_for_owner(thread);
            let card = fresh_card(thread);
            ThreadExpected {
                position: i + 1,
                thread_id: thread.thread_id.clone(),
                band: band as u8,
                band_slug: band_slug(band),
                tier: tier as u8,
                tier_slug: tier.category_slug(),
                in_top_five: i < PRIORITY_TOP_N,
                signals: Signals {
                    urgency_rank: effective_urgency_rank(thread),
                    is_focus_project: is_focus_project(thread, &focus),
                    has_action_for_owner: has_action,
                    updated_at: thread.updated_at.clone(),
                    card_fresh: card.is_some(),
                    effective_urgency: card_urgency(thread).map(Urgency::as_str),
                    has_live_input_request: has_live_input_request(thread),
                    card_waiting_for_answer: card.is_some_and(|c| c.waiting_for_answer),
                    card_ready_for_review_or_settle: card
                        .is_some_and(|c| c.ready_for_review_or_settle),
                    is_waiting_category: is_waiting_category(thread),
                    is_blocked_or_broken: is_blocked_or_broken(thread),
                    is_review_category: is_review_category(thread),
                    is_ready_for_review_or_merge: is_ready_for_review_or_merge(thread, has_action),
                    is_low_done_without_action: is_low_done_without_action(thread),
                    is_finished_status: is_finished_status(&thread.status),
                    is_active_status: is_active_status(&thread.status),
                    has_open_pr: thread.has_open_pr(),
                    has_failing_pr_checks: thread.has_failing_pr_checks(),
                },
            }
        })
        .collect();
    CaseExpected {
        schema: SCHEMA,
        case: input.case,
        now: input.now,
        focus_projects: focus,
        top_n: PRIORITY_TOP_N,
        order,
        top_five,
        threads: rows,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[test]
fn pulse_fixtures_match_rust_ranking() {
    let dir = fixtures_dir();
    let update = std::env::var(UPDATE_ENV).is_ok_and(|v| v == "1");
    let mut cases: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".input.json").map(str::to_owned)
        })
        .collect();
    cases.sort();
    assert!(
        cases.len() >= 12,
        "expected at least 12 cases, found {cases:?}"
    );

    let mut failures = Vec::new();
    for case in &cases {
        let raw = fs::read_to_string(dir.join(format!("{case}.input.json"))).unwrap();
        let input: CaseInput =
            serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{case}.input.json: {e}"));
        assert_eq!(&input.case, case, "case name must match file name");
        let mut actual = serde_json::to_string_pretty(&expected_for(input)).unwrap();
        actual.push('\n');
        let path = dir.join(format!("{case}.expected.json"));
        if update {
            fs::write(&path, &actual).unwrap();
        } else if fs::read_to_string(&path).ok().as_deref() != Some(actual.as_str()) {
            failures.push(format!("{case}.expected.json differs:\n{actual}"));
        }
    }

    // No orphaned expected files.
    let expected_cases: BTreeSet<String> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            name.strip_suffix(".expected.json").map(str::to_owned)
        })
        .collect();
    let input_cases: BTreeSet<String> = cases.iter().cloned().collect();
    assert_eq!(
        expected_cases, input_cases,
        "input/expected files must pair up"
    );

    // SHA256SUMS over every fixture JSON file, `shasum -a 256 -c` compatible.
    let mut json_files: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".json"))
        .collect();
    json_files.sort();
    let mut sums = String::new();
    for name in &json_files {
        let bytes = fs::read(dir.join(name)).unwrap();
        let _ = writeln!(&mut sums, "{}  {name}", sha256_hex(&bytes));
    }
    let sums_path = dir.join("SHA256SUMS");
    if update {
        fs::write(&sums_path, &sums).unwrap();
    } else if fs::read_to_string(&sums_path).ok().as_deref() != Some(sums.as_str()) {
        failures.push(format!("SHA256SUMS differs:\n{sums}"));
    }

    assert!(
        failures.is_empty(),
        "pulse fixtures drifted from the Rust ranking; if intended, rerun with \
         {UPDATE_ENV}=1 and review the diff.\n\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn a_card_with_another_action_field_is_refused() {
    for action in [
        "\"action_for_example\":\"b\"",
        "\"action_for_owner\":\"a\",\"action_for_example\":\"b\"",
    ] {
        let card = format!(
            "{{\"urgency\":\"low\",{action},\"summarized_updated_at\":\"t\",\"fingerprint_matches\":true}}"
        );
        assert!(
            serde_json::from_str::<CardInput>(&card).is_err(),
            "{action}"
        );
    }
}
