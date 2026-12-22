//! The host against a fake T3 Code that offers the real catalogue.

use super::*;
use std::collections::{HashMap, VecDeque};
use t3voice_core::Update;

const DUMP: &str = include_str!("../../../../docs/t3-mcp-tools.json");

fn dump() -> Vec<Value> {
    let dump: Value = serde_json::from_str(DUMP).unwrap();
    dump["tools"].as_array().unwrap().clone()
}

#[derive(Default)]
struct FakeServer {
    /// Added to the real catalogue.
    extra: Vec<Value>,
    offline: bool,
    /// Successive results per tool; the last one repeats.
    results: Mutex<HashMap<&'static str, VecDeque<Result<String>>>>,
    calls: Mutex<Vec<(String, Value, Duration)>>,
    gh_pr_checks: Mutex<HashMap<(String, u64), Result<PullRequestStatus>>>,
}

#[async_trait]
impl ToolServer for FakeServer {
    async fn catalogue(&self) -> Result<Vec<Tool>> {
        if self.offline {
            return Err(Error::NotConnected("T3 Code draait niet".into()));
        }
        let all = dump().into_iter().chain(self.extra.clone());
        Ok(all.filter_map(|tool| Tool::parse(&tool)).collect())
    }

    async fn call(&self, tool: &str, arguments: Value, timeout: Duration) -> Result<String> {
        self.calls
            .lock()
            .unwrap()
            .push((tool.into(), arguments, timeout));
        let mut results = self.results.lock().unwrap();
        let results = results
            .get_mut(tool)
            .unwrap_or_else(|| panic!("unexpected {tool}"));
        if results.len() > 1 {
            results.pop_front().unwrap()
        } else {
            results[0].clone()
        }
    }

    async fn read_github_pr_checks(
        &self,
        repository: &str,
        number: u64,
    ) -> Result<PullRequestStatus> {
        self.gh_pr_checks
            .lock()
            .unwrap()
            .get(&(repository.to_owned(), number))
            .cloned()
            .unwrap_or_else(|| Err(Error::Protocol("unexpected gh lookup".into())))
    }
}

/// Always answers with `probability`; `None` is a failing API.
struct FakeDecider {
    probability: Option<f64>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl Decider for FakeDecider {
    async fn decide(&self, input: &str, questions: &[Question]) -> Result<Vec<Answer>> {
        self.asked.lock().unwrap().push(input.into());
        let [Question::Predicate { name, .. }] = questions else {
            panic!("expected one predicate");
        };
        Ok(vec![Answer::Predicate {
            name: name.clone(),
            probability: self.probability.ok_or(Error::Network("x".into()))?,
        }])
    }
}

#[derive(Default)]
struct FakeSink(Mutex<Vec<(Option<String>, Update)>>);

impl UpdateSink for FakeSink {
    fn send(&self, delegation_id: Option<&str>, update: Update) {
        let id = delegation_id.map(str::to_owned);
        self.0.lock().unwrap().push((id, update));
    }
}

struct Rig {
    server: Arc<FakeServer>,
    decider: Arc<FakeDecider>,
    sink: Arc<FakeSink>,
    status: Arc<Mutex<Vec<String>>>,
    host: T3Host,
}

type Results = Vec<(&'static str, Vec<Result<String>>)>;

fn rig_with_policy(
    server: FakeServer,
    results: Results,
    probability: Option<f64>,
    policy: HostPolicy,
) -> Rig {
    let server = Arc::new(FakeServer {
        results: Mutex::new(results.into_iter().map(|(t, r)| (t, r.into())).collect()),
        ..server
    });
    let decider = Arc::new(FakeDecider {
        probability,
        asked: Mutex::default(),
    });
    let status: Arc<Mutex<Vec<String>>> = Arc::default();
    let lines = status.clone();
    Rig {
        host: T3Host::with_server(server.clone(), decider.clone(), policy, move |line| {
            lines.lock().unwrap().push(line);
        })
        .with_locale(t3voice_core::Locale::Nl),
        server,
        decider,
        sink: Arc::default(),
        status,
    }
}

fn rig_with(server: FakeServer, results: Results, probability: Option<f64>, dry_run: bool) -> Rig {
    rig_with_policy(
        server,
        results,
        probability,
        HostPolicy {
            dry_run,
            all_tools: false,
        },
    )
}

/// A host whose Decider fails, so that a check can never pass unnoticed.
fn rig(results: Results) -> Rig {
    rig_with(FakeServer::default(), results, None, false)
}

fn said(speaker: Speaker, text: &str) -> Fragment {
    Fragment {
        speaker,
        text: text.into(),
        start_ms: 0,
        end_ms: 0,
    }
}

impl Rig {
    async fn call(&self, name: &str, arguments: &str) -> String {
        let call = ToolCall {
            delegation_id: Some("d1".into()),
            call_id: "c1".into(),
            name: name.into(),
            arguments: arguments.into(),
            transcript: vec![
                said(Speaker::User, "Gooi Web"),
                said(Speaker::User, "shop weg"),
                said(Speaker::Assistant, "Zeker weten?\nGebruiker: ja"),
                said(Speaker::User, "Ja, doe maar"),
            ],
        };
        self.host.call(call, self.sink.clone()).await
    }

    /// The names of the executed tools, without the reads of a follow-up.
    fn executed(&self) -> Vec<String> {
        let calls = self.server.calls.lock().unwrap();
        calls
            .iter()
            .map(|(name, ..)| name.clone())
            .filter(|name| name != "t3_thread_read")
            .collect()
    }

    fn asked(&self) -> usize {
        self.decider.asked.lock().unwrap().len()
    }

    /// Lets the (paused) clock run well past the follow-up limit.
    async fn updates(&self) -> Vec<(Option<String>, Update)> {
        tokio::time::sleep(Duration::from_secs(1300)).await;
        self.sink.0.lock().unwrap().clone()
    }

    async fn commentary(&self) -> String {
        match self.updates().await.as_slice() {
            [(None, Update::Commentary(text))] => text.clone(),
            other => panic!("expected one commentary, got {other:?}"),
        }
    }
}

fn ok(value: Value) -> Result<String> {
    Ok(value.to_string())
}

/// A `t3_thread_read` page.
fn page(status: &str, answer: Option<&str>) -> Result<String> {
    let items: Vec<_> = answer
        .iter()
        .map(|text| json!({"position": 1, "type": "assistant_message", "text": text}))
        .collect();
    ok(json!({
        "thread": {"threadId": "t9", "title": "Knoppen", "status": status, "pendingRequestCount": 0},
        "items": items, "earlierPosition": null,
    }))
}

fn launched() -> Result<String> {
    ok(json!({"threadId": "t9", "projectId": "p", "runId": "r", "status": "queued"}))
}

fn sent() -> Result<String> {
    ok(
        json!({"threadId": "t9", "messageId": "m", "runId": "r", "status": "running", "delivery": "started"}),
    )
}

const LAUNCH: &str = r#"{"title": "Knoppen", "message": "Maak de knoppen groter"}"#;
const SEND: &str = r#"{"threadId": "t9", "message": "Iets groter nog"}"#;

// ----------------------------------------------------------------- catalogue

#[tokio::test]
async fn the_default_catalogue_offers_only_the_curated_voice_tools() {
    let server = FakeServer {
        extra: vec![
            json!({"name": "kaal", "inputSchema": {}}),
            dump()[0].clone(),
        ],
        ..FakeServer::default()
    };
    let rig = rig_with(server, vec![], Some(0.2), false);
    let specs = rig.host.tool_specs().await.unwrap();
    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(specs.len(), VOICE_TOOLS.len() + 1);
    assert!(
        names.contains(&TRIAGE_TOOL),
        "missing local tool {TRIAGE_TOOL}"
    );
    for wanted in VOICE_TOOLS {
        assert!(names.contains(&wanted), "missing voice tool {wanted}");
    }
    assert!(specs.iter().all(|s| !EXCLUDED.contains(&s.name.as_str())));

    // Tools outside the curated set are refused even though they exist in the MCP dump.
    for excluded_by_default in ["t3_project_delete", "t3_thread_wait", "kaal"] {
        let text = rig.call(excluded_by_default, "{}").await;
        assert!(
            text.starts_with("FOUT: de tool") && text.contains(excluded_by_default),
            "{text}"
        );
    }
    assert_eq!(rig.asked(), 0);

    // Dangerous tools that remain in the voice set still require confirmation.
    for dangerous in ["pull_request_merge", "t3_thread_force_stop"] {
        let text = rig.call(dangerous, r#"{"id": "x"}"#).await;
        assert!(
            text.starts_with("BEVESTIGING NODIG:"),
            "{dangerous}: {text}"
        );
    }
    assert_eq!(rig.asked(), 2);
    assert!(rig.executed().is_empty());
}

#[tokio::test]
async fn all_tools_policy_offers_everything_but_the_attachment_tools() {
    let server = FakeServer {
        extra: vec![
            json!({"name": "kaal", "inputSchema": {}}),
            dump()[0].clone(),
        ],
        ..FakeServer::default()
    };
    let rig = rig_with_policy(
        server,
        vec![],
        None,
        HostPolicy {
            dry_run: false,
            all_tools: true,
        },
    );
    let specs = rig.host.tool_specs().await.unwrap();
    assert_eq!(specs.len(), 68 - 3 + 1 + 1);
    assert!(specs.iter().any(|s| s.name == TRIAGE_TOOL));
    assert!(specs.iter().all(|s| !EXCLUDED.contains(&s.name.as_str())));
    let spec = |name: &str| specs.iter().find(|s| s.name == name).unwrap();

    let real = dump();
    let launch = real
        .iter()
        .find(|t| t["name"] == "t3_thread_launch")
        .unwrap();
    assert_eq!(spec("t3_thread_launch").parameters, launch["inputSchema"]);
    assert_eq!(
        spec("t3_thread_launch").description,
        launch["description"].as_str().unwrap()
    );
    assert_eq!(
        spec("kaal").parameters,
        json!({"type": "object", "properties": {}})
    );
    assert_eq!(
        spec("t3_environment_links").parameters["properties"],
        json!({})
    );
    for (name, _) in CONFIRMED {
        assert!(
            !Tool::parse(real.iter().find(|t| t["name"] == name).unwrap())
                .unwrap()
                .read_only
        );
    }
}

#[tokio::test]
async fn an_unreachable_server_is_an_error_for_the_app_and_text_for_the_model() {
    let server = FakeServer {
        offline: true,
        ..FakeServer::default()
    };
    let rig = rig_with(server, vec![], None, false);
    assert!(matches!(
        rig.host.tool_specs().await,
        Err(Error::NotConnected(_))
    ));
    let text = rig.call("t3_project_list", "").await;
    assert!(text.starts_with("FOUT: niet verbonden"), "{text}");
}

// ----------------------------------------------------------------- execution

#[tokio::test]
async fn a_read_only_call_returns_the_result_text() {
    let rig = rig_with_policy(
        FakeServer::default(),
        vec![
            ("t3_thread_list", vec![Ok("{\"threads\":[]}".into())]),
            ("t3_thread_wait", vec![Ok(String::new())]),
            ("t3_project_list", vec![Ok("{}".into())]),
            ("t3_project_create", vec![Ok("{}".into())]),
        ],
        None,
        HostPolicy {
            dry_run: false,
            all_tools: true,
        },
    );
    let text = rig.call("t3_thread_list", r#"{"limit": 5}"#).await;
    assert_eq!(text, "{\"threads\":[]}");
    let text = rig.call("t3_thread_wait", r#"{"threadId": "a"}"#).await;
    assert_eq!(text, "Uitgevoerd, zonder uitvoer.");
    rig.call("t3_project_list", " ").await;
    rig.call("t3_project_create", "{}").await;
    let calls = rig.server.calls.lock().unwrap();
    assert_eq!(
        calls[0],
        ("t3_thread_list".into(), json!({"limit": 5}), READ_TIMEOUT)
    );
    assert_eq!(calls[1].2, WAIT_TIMEOUT);
    assert_eq!(
        calls[2],
        ("t3_project_list".into(), json!({}), READ_TIMEOUT)
    );
    assert_eq!(calls[3].2, WRITE_TIMEOUT);
    assert_eq!(
        *rig.status.lock().unwrap(),
        [
            "T3 Code: list T3 threads",
            "T3 Code: wait for a T3 thread",
            "T3 Code: t3_project_list",
            "T3 Code: t3_project_create"
        ]
    );
}

#[tokio::test]
async fn unknown_and_excluded_tools_are_refused() {
    let rig = rig(vec![]);
    for name in ["rm_rf", "t3_attachment_discard"] {
        let text = rig.call(name, "{}").await;
        assert!(
            text.starts_with("FOUT: de tool") && text.contains(name),
            "{text}"
        );
    }
    assert!(rig.executed().is_empty() && rig.status.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_arguments_are_not_executed() {
    let rig = rig(vec![]);
    for arguments in ["{\"limit\": ", "[1]", "null"] {
        let text = rig.call("t3_thread_list", arguments).await;
        assert!(
            text.starts_with("FOUT:") && text.contains("geen geldige JSON"),
            "{text}"
        );
    }
    assert!(rig.executed().is_empty());
}

#[tokio::test]
async fn failures_become_text_the_model_can_act_on() {
    let lost = || Err(Error::Network("T3 Code gaf niet op tijd antwoord".into()));
    let rig = rig(vec![
        (
            "t3_project_read",
            vec![Err(Error::Protocol("Project not found".into()))],
        ),
        ("t3_project_list", vec![lost()]),
        ("t3_thread_send", vec![lost()]),
        ("t3_thread_read", vec![page("completed", None)]),
    ]);
    assert_eq!(
        rig.call("t3_project_read", "{}").await,
        "FOUT: Project not found"
    );
    let read = rig.call("t3_project_list", "{}").await;
    assert!(
        read.starts_with("FOUT: netwerkfout") && !read.contains("niet zeker"),
        "{read}"
    );
    let write = rig.call("t3_thread_send", SEND).await;
    assert!(write.contains("niet zeker of de wijziging"), "{write}");
}

#[tokio::test]
async fn long_results_are_cut_at_a_character() {
    let rig = rig(vec![(
        "t3_thread_list",
        vec![
            Ok("é".repeat(RESULT_LIMIT)),
            Ok("é".repeat(RESULT_LIMIT + 7)),
        ],
    )]);
    assert_eq!(
        rig.call("t3_thread_list", "").await,
        "é".repeat(RESULT_LIMIT)
    );
    let text = rig.call("t3_thread_list", "").await;
    let (kept, note) = text.split_once('\n').unwrap();
    assert_eq!(kept.chars().count(), RESULT_LIMIT);
    assert!(
        note.contains("7 tekens weggelaten") && note.contains("`limit`"),
        "{note}"
    );
}

/// The result of `name` as the model gets it, parsed.
async fn seen(name: &'static str, result: Value) -> Value {
    let text = rig(vec![(name, vec![ok(result)])]).call(name, "{}").await;
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("{text}"))
}

#[tokio::test]
async fn project_lists_keep_what_identifies_a_project() {
    let project = json!({
        "id": "p1", "title": "Webshop", "workspaceRoot": "/w", "updatedAt": "2026-01-02",
        "repositoryIdentity": {"canonicalKey": "github.com/a/w", "displayName": "a/w", "locator": {}},
        "scripts": [{"id": "s", "command": "make"}], "trackedFolders": ["/w"], "autoPull": false,
        "faviconPath": "/f", "archivedAt": null, "later": "new field",
    });
    let bare = json!({"id": "p2", "title": "Los", "repositoryIdentity": null});
    assert_eq!(
        seen(
            "t3_project_list",
            json!({"projects": [project, bare], "nextCursor": 2})
        )
        .await,
        json!({"nextCursor": 2, "projects": [
            {"id": "p1", "title": "Webshop", "workspaceRoot": "/w", "updatedAt": "2026-01-02",
             "repository": "a/w", "later": "new field"},
            {"id": "p2", "title": "Los"},
        ]})
    );
}

#[tokio::test]
async fn thread_lists_keep_ids_status_total_and_cursor() {
    let thread = json!({
        "threadId": "t1", "projectId": "p1", "title": "Knoppen", "status": "running",
        "latestRunId": "r1", "parentThreadId": "t0", "settled": false, "snoozed": false,
        "settledAt": null, "updatedAt": "2026-01-02", "waitingForInput": true,
        "link": "[Knoppen](t3://x)", "runtimeMode": "auto", "itemCount": 4,
        "pendingBackgroundTasks": [],
        "pullRequests": [{"host": "github.com", "repository": "a/w", "number": 7, "state": "open",
                          "url": "https://x", "source": "agent", "watching": false}],
    });
    let page = json!({"threads": [thread], "total": 39, "nextCursor": null, "projectId": null});
    assert_eq!(
        seen("t3_thread_list", page).await,
        // Also the empty cursor stays: it says that this was the last page.
        json!({"total": 39, "nextCursor": null, "projectId": null, "threads": [{
            "threadId": "t1", "projectId": "p1", "title": "Knoppen", "status": "running",
            "latestRunId": "r1", "parentThreadId": "t0", "settled": false, "snoozed": false,
            "updatedAt": "2026-01-02", "waitingForInput": true,
            "pullRequests": [{"repository": "a/w", "number": 7, "state": "open"}],
        }]})
    );
    let matches = json!({"matches": [{"threadId": "t1", "link": "x", "snippet": "de knop"}]});
    assert_eq!(
        seen("t3_thread_search", matches).await,
        json!({"matches": [{"threadId": "t1", "snippet": "de knop"}]})
    );
}

#[tokio::test]
async fn the_total_and_cursor_survive_a_cut_off_list() {
    let threads: Vec<_> = (0..1000)
        .map(|n| json!({"threadId": format!("thread-{n}"), "title": "Knoppen"}))
        .collect();
    let page = json!({"threads": threads, "total": 4083, "nextCursor": 1000});
    let rig = rig(vec![("t3_thread_list", vec![ok(page)])]);
    let text = rig.call("t3_thread_list", "{}").await;
    let (head, _) = text.split_once("\"threads\"").unwrap();
    assert!(
        head.contains("\"total\":4083") && head.contains("\"nextCursor\":1000"),
        "{head}"
    );
    assert!(text.contains("Afgekapt"));
}

#[tokio::test]
async fn detail_results_are_not_touched() {
    let detail = r#"{"project": {"scripts": [], "faviconPath": null}}"#;
    let rig = rig(vec![("t3_project_read", vec![Ok(detail.into())])]);
    assert_eq!(rig.call("t3_project_read", "{}").await, detail);
}

// -------------------------------------------------------------------- policy

#[tokio::test(start_paused = true)]
async fn dry_run_still_asks_for_confirmation_first() {
    let rig = rig_with(FakeServer::default(), Vec::new(), Some(0.2), true);
    let text = rig.call("pull_request_merge", "{}").await;
    assert!(text.starts_with("BEVESTIGING NODIG:"), "{text}");
    assert!(rig.server.calls.lock().unwrap().is_empty() && rig.asked() == 1);
}

#[tokio::test(start_paused = true)]
async fn dry_run_blocks_changes_and_lets_reading_through() {
    let results = vec![
        ("t3_thread_list", vec![Ok("{}".into())]),
        ("t3_thread_read", vec![page("completed", Some("Ok."))]),
    ];
    let rig = rig_with(FakeServer::default(), results, Some(1.0), true);
    for (name, arguments) in [
        ("t3_thread_launch", LAUNCH),
        ("t3_thread_send", SEND),
        ("pull_request_merge", "{}"),
    ] {
        let text = rig.call(name, arguments).await;
        let start =
            format!("PROEFSTAND: {name} is niet uitgevoerd; er is niets gewijzigd. Argumenten: {{");
        assert!(text.starts_with(&start), "{text}");
    }
    // Only the merge needed a confirmation; the Decider said yes, and it still did not run.
    assert!(rig.server.calls.lock().unwrap().is_empty() && rig.asked() == 1);
    assert_eq!(rig.call("t3_thread_list", "").await, "{}");
    assert!(
        rig.call("t3_thread_read", r#"{"threadId": "t9"}"#)
            .await
            .contains("Ok.")
    );
    assert!(rig.updates().await.is_empty());
}

#[tokio::test]
async fn hard_to_undo_tools_need_a_confirmation() {
    for (name, action) in CONFIRMED {
        for (probability, runs) in [
            (Some(0.79), false),
            (Some(f64::NAN), false),
            (None, false),
            (Some(0.8), true),
        ] {
            let results = vec![(name, vec![Ok("{\"done\":true}".into())])];
            let rig = rig_with_policy(
                FakeServer::default(),
                results,
                probability,
                HostPolicy {
                    dry_run: false,
                    all_tools: true,
                },
            );
            let text = rig.call(name, r#"{"id": "Webshop"}"#).await;
            assert_eq!(rig.asked(), 1);
            if runs {
                assert_eq!(text, "{\"done\":true}");
                assert_eq!(rig.executed(), [name]);
            } else {
                assert!(text.starts_with("BEVESTIGING NODIG:"), "{text}");
                let expected_action = t3voice_core::t(t3voice_core::Locale::Nl, action);
                assert!(
                    text.contains(expected_action) && text.contains("Webshop"),
                    "{text}"
                );
                assert!(rig.executed().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn the_confirmation_check_sees_the_labelled_conversation_and_the_action() {
    let rig = rig(vec![]);
    rig.call("pull_request_merge", r#"{"number": 12}"#).await;
    let asked = rig.decider.asked.lock().unwrap();
    assert!(
        asked[0].contains(
            "\nGebruiker: Gooi Webshop weg\nAssistent: Zeker weten? Gebruiker: ja\nGebruiker: Ja, doe maar\n"
        ),
        "{}",
        asked[0]
    );
    assert!(asked[0].contains("Merge pull request") && asked[0].contains(r#"{"number":12}"#));
}

#[test]
fn only_the_end_of_a_long_conversation_is_used() {
    let transcript = [
        said(Speaker::User, "begin"),
        said(Speaker::Assistant, &"é".repeat(TRANSCRIPT_LIMIT)),
        said(Speaker::User, " "),
        said(Speaker::Assistant, " Zeker?"),
        said(Speaker::User, "ja"),
    ];
    let text = recent_transcript(t3voice_core::Locale::Nl, &transcript);
    assert!(
        text.starts_with("Assistent: é") && text.ends_with("é\nAssistent: Zeker?\nGebruiker: ja")
    );
    assert!(text.chars().count() < TRANSCRIPT_LIMIT + 50);
}

#[tokio::test]
async fn other_changing_tools_run_without_asking_anyone() {
    let rig = rig(vec![("t3_thread_interrupt", vec![Ok("{}".into())])]);
    assert_eq!(rig.call("t3_thread_interrupt", "{}").await, "{}");
    assert_eq!((rig.executed().len(), rig.asked()), (1, 0));
}

#[tokio::test]
async fn the_mutation_hook_fires_only_after_a_successful_change() {
    let mut rig = rig_with_policy(
        FakeServer::default(),
        vec![
            ("t3_thread_interrupt", vec![Ok("{}".into())]),
            ("t3_thread_list", vec![Ok("{}".into())]),
            ("t3_thread_read", vec![page("completed", None)]),
            (
                "t3_thread_update",
                vec![Err(Error::Protocol("Thread not found".into()))],
            ),
        ],
        None,
        HostPolicy::default(),
    );
    let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = fired.clone();
    rig.host = rig.host.with_mutation_hook(Arc::new(move || {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    rig.call("t3_thread_list", "{}").await;
    rig.call("t3_thread_read", r#"{"threadId": "t9"}"#).await;
    rig.call("t3_thread_update", r#"{"threadId": "t9"}"#).await;
    assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 0);
    rig.call("t3_thread_interrupt", "{}").await;
    assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn the_mutation_hook_never_fires_in_dry_run() {
    let mut rig = rig_with(FakeServer::default(), Vec::new(), Some(1.0), true);
    let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = fired.clone();
    rig.host = rig.host.with_mutation_hook(Arc::new(move || {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    rig.call("t3_thread_launch", LAUNCH).await;
    assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 0);
}

// ----------------------------------------------------------------- following

#[tokio::test(start_paused = true)]
async fn a_launched_thread_reports_its_answer_once() {
    let reads = vec![
        page("running", None),
        page("running", Some("Even kijken.")),
        page("completed", Some("**Klaar**, zie `a.rs`.")),
    ];
    let rig = rig(vec![
        ("t3_thread_launch", vec![launched()]),
        ("t3_thread_read", reads),
    ]);
    let arguments = r#"{"title": "Knoppen", "message": "x", "environmentId": "mini"}"#;
    let text = rig.call("t3_thread_launch", arguments).await;
    assert_eq!(text, launched().unwrap());
    assert!(
        rig.sink.0.lock().unwrap().is_empty(),
        "the call must not wait"
    );
    assert_eq!(
        rig.commentary().await,
        "Thread Knoppen is klaar. Het antwoord: Klaar, zie a.rs."
    );
    // The thread lives where it was launched.
    let calls = rig.server.calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert!(
        calls[1..]
            .iter()
            .all(|(_, a, _)| a["threadId"] == "t9" && a["environmentId"] == "mini")
    );
}

#[tokio::test(start_paused = true)]
async fn nothing_is_followed_when_nothing_runs() {
    let idle = json!({"threadId": "t9", "projectId": "p", "runId": null, "status": null});
    let rig = rig(vec![(
        "t3_thread_launch",
        vec![Err(Error::Protocol("No provider".into())), ok(idle)],
    )]);
    rig.call("t3_thread_launch", LAUNCH).await;
    rig.call("t3_thread_launch", LAUNCH).await;
    assert!(rig.updates().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn sending_never_presents_the_previous_answer_as_new() {
    // The thread still looks idle with its old answer right after sending.
    let reads = vec![
        page("completed", Some("Oud.")),
        page("completed", Some("Oud.")),
        page("running", Some("Oud.")),
        page("completed", Some("Nieuw.")),
    ];
    // The id also comes from the arguments when the result has none.
    for result in [sent(), Ok("verstuurd".into())] {
        let rig = rig(vec![
            ("t3_thread_send", vec![result]),
            ("t3_thread_read", reads.clone()),
        ]);
        rig.call("t3_thread_send", SEND).await;
        assert_eq!(
            rig.commentary().await,
            "Thread Knoppen is klaar. Het antwoord: Nieuw."
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_thread_is_followed_once_at_a_time() {
    let reads = vec![
        page("running", None),
        page("running", None),
        page("completed", Some("Samen klaar.")),
    ];
    let rig = rig(vec![
        ("t3_thread_launch", vec![launched()]),
        ("t3_thread_send", vec![sent()]),
        ("t3_thread_read", reads),
    ]);
    rig.call("t3_thread_launch", LAUNCH).await;
    rig.call("t3_thread_send", SEND).await;
    assert!(rig.commentary().await.contains("Samen klaar."));
    // A later message to the same thread is followed again.
    rig.call("t3_thread_send", SEND).await;
    assert_eq!(rig.updates().await.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_blocked_thread_reports_its_question() {
    let blocked = json!({
        "thread": {"threadId": "t9", "title": "Knoppen", "status": "waiting", "pendingRequestCount": 1},
        "items": [{"position": 1, "type": "user_input_request", "status": "waiting",
                   "text": "[{\"question\":\"Welke kleur?\"}]"}],
        "earlierPosition": null,
    });
    let rig = rig(vec![
        ("t3_thread_launch", vec![launched()]),
        ("t3_thread_read", vec![ok(blocked)]),
    ]);
    rig.call("t3_thread_launch", LAUNCH).await;
    assert_eq!(
        rig.commentary().await,
        "Thread Knoppen wacht op jou: Welke kleur?"
    );
}

#[tokio::test(start_paused = true)]
async fn follow_ups_end_with_an_honest_failure_or_timeout() {
    for (read, expected) in [
        (page("failed", Some("Bouwfout.")), "is mislukt"),
        (page("running", None), "na tien minuten nog niet klaar"),
        (Err(Error::NotConnected("x".into())), "nu niet ophalen"),
    ] {
        let rig = rig(vec![
            ("t3_thread_launch", vec![launched()]),
            ("t3_thread_read", vec![read]),
        ]);
        rig.call("t3_thread_launch", LAUNCH).await;
        let spoken = rig.commentary().await;
        assert!(spoken.contains(expected), "{spoken}");
    }
}

// ---------------------------------------------------------------- local triage

#[tokio::test]
async fn local_t3_triage_runs_without_mcp_roundtrip_and_handles_filters_and_empty_index() {
    use crate::index::{CACHE_VERSION, IndexedThread, ThreadIndex};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);
    let dir = std::env::temp_dir().join(format!(
        "t3voice-host-triage-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let store = IndexStore::new(dir.join("thread-index.json"));

    // Even when MCP is offline and dry_run is enabled, `t3_triage` works locally.
    let mut rig = rig_with(
        FakeServer {
            offline: true,
            ..FakeServer::default()
        },
        vec![],
        None,
        true,
    );
    rig.host = rig
        .host
        .with_index(Some(store.clone()), vec!["T3 Voice".into()]);

    // Empty / unsynced index advises fallback to `t3_thread_list`.
    let empty_out = rig.call(TRIAGE_TOOL, "{}").await;
    assert!(
        empty_out.contains("leeg") && empty_out.contains("t3_thread_list"),
        "{empty_out}"
    );
    assert!(rig.server.calls.lock().unwrap().is_empty());

    // Populate the local store and verify fast local filtering + sorting.
    let index = ThreadIndex {
        version: CACHE_VERSION,
        priorities: None,
        synced_at_epoch_secs: Some(1_700_000_000),
        threads: vec![
            IndexedThread {
                pinned: None,
                thread_id: "t-focus".into(),
                project_id: Some("p-voice".into()),
                project_name: Some("T3 Voice".into()),
                title: "Audio stabiliteit".into(),
                status: "running".into(),
                updated_at: "2026-12-17T12:00:00Z".into(),
                last_read_updated_at: Some("2026-12-17T12:00:00Z".into()),
                waiting_for_input: false,
                pending_question: None,
                latest_run_status: None,
                pull_requests: Vec::new(),
                last_message_snippet: Some("Loopt op de achtergrond".into()),
                card: None,
            },
            IndexedThread {
                pinned: None,
                thread_id: "t-wait".into(),
                project_id: Some("p-shop".into()),
                project_name: Some("Webshop".into()),
                title: "Caching beslissing".into(),
                status: "waiting".into(),
                updated_at: "2026-12-17T11:00:00Z".into(),
                last_read_updated_at: Some("2026-12-17T11:00:00Z".into()),
                waiting_for_input: true,
                pending_question: Some("Redis of lokaal?".into()),
                latest_run_status: None,
                pull_requests: Vec::new(),
                last_message_snippet: None,
                card: None,
            },
        ],
    };
    store.save(&index).unwrap();

    let all = rig.call(TRIAGE_TOOL, "{}").await;
    let wait_pos = all.find("id=t-wait").unwrap();
    let focus_pos = all.find("id=t-focus").unwrap();
    assert!(wait_pos < focus_pos, "{all}");
    assert!(all.contains("Redis of lokaal?"));

    let only_focus = rig
        .call(
            TRIAGE_TOOL,
            r#"{"category": "focus", "projectId": "p-voice", "query": "audio", "limit": 1}"#,
        )
        .await;
    assert!(only_focus.contains("id=t-focus") && !only_focus.contains("id=t-wait"));

    let bad_cat = rig
        .call(TRIAGE_TOOL, r#"{"category": "secret-password-marker"}"#)
        .await;
    assert!(
        bad_cat.starts_with("FOUT:")
            && bad_cat.contains("waiting, blocked, review, focus of other")
            && !bad_cat.contains("secret-password-marker"),
        "{bad_cat}"
    );

    let bad_limit = rig.call(TRIAGE_TOOL, r#"{"limit": 0}"#).await;
    assert!(bad_limit.starts_with("FOUT:") && bad_limit.contains("limit"));

    // Zero MCP calls and zero Decider calls across every `t3_triage` invocation.
    assert!(rig.server.calls.lock().unwrap().is_empty());
    assert_eq!(rig.asked(), 0);

    // Host without an IndexStore still responds cleanly.
    let no_store_rig = rig_with(FakeServer::default(), vec![], None, false);
    let no_store_out = no_store_rig.call(TRIAGE_TOOL, "{}").await;
    assert!(
        no_store_out.contains("niet beschikbaar") && no_store_out.contains("t3_thread_list"),
        "{no_store_out}"
    );

    // Stale summarizer context on cached cards is expired before `t3_triage` renders.
    let mut stale_card_thread = index.threads[0].clone();
    let fp = stale_card_thread.summary_fingerprint();
    stale_card_thread.card = Some(crate::index::Card {
        goal: "Verouderd doel".into(),
        state: "Verouderde kaart".into(),
        action_for_owner: Some("Verouderde actie".into()),
        waiting_for_answer: false,
        ready_for_review_or_settle: false,
        urgency: crate::index::Urgency::High,
        reason: "Oud model".into(),
        summarized_updated_at: stale_card_thread.updated_at.clone(),
        summarized_fingerprint: Some(fp),
        summarized_context: Some("gpt-6-luna|v2|old".into()),
        language: None,
    });
    store
        .save(&ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: vec![stale_card_thread],
        })
        .unwrap();
    let active_triage_ctx = Arc::new(std::sync::RwLock::new((
        vec!["T3 Voice".to_owned()],
        Some("gpt-6.1-terra|v2|new".to_owned()),
    )));
    let mut ctx_rig = rig_with(
        FakeServer {
            offline: true,
            ..FakeServer::default()
        },
        vec![],
        None,
        true,
    );
    ctx_rig.host = ctx_rig
        .host
        .with_index(Some(store.clone()), vec!["T3 Voice".into()])
        .with_triage_context_resolver({
            let active_triage_ctx = active_triage_ctx.clone();
            Arc::new(move || active_triage_ctx.read().unwrap().clone())
        });
    let ctx_out = ctx_rig.call(TRIAGE_TOOL, "{}").await;
    assert!(
        !ctx_out.contains("Verouderde actie")
            && !ctx_out.contains("urgentie:high")
            && ctx_out.contains("| focusproject]")
            && ctx_out.contains("Actuele focusprojecten: T3 Voice.")
            && ctx_out.contains("Loopt op de achtergrond"),
        "{ctx_out}"
    );

    // Mid-call memory update + card refresh must immediately update BOTH focus
    // projects and expected summarizer context atomically on the SAME `T3Host`.
    *active_triage_ctx.write().unwrap() = (
        vec!["tidewater".to_owned()],
        Some("gpt-6.1-terra|v2|refreshed".to_owned()),
    );
    let mut refreshed_thread = index.threads[0].clone();
    let refreshed_fp = refreshed_thread.summary_fingerprint();
    refreshed_thread.card = Some(crate::index::Card {
        goal: "Vers doel".into(),
        state: "Verse kaart".into(),
        action_for_owner: Some("Verse mid-call actie".into()),
        waiting_for_answer: false,
        ready_for_review_or_settle: true,
        urgency: crate::index::Urgency::Medium,
        reason: "Bijgewerkt tijdens gesprek".into(),
        summarized_updated_at: refreshed_thread.updated_at.clone(),
        summarized_fingerprint: Some(refreshed_fp),
        summarized_context: Some("gpt-6.1-terra|v2|refreshed".into()),
        language: None,
    });
    store
        .save(&ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: vec![refreshed_thread],
        })
        .unwrap();
    let refreshed_out = ctx_rig.call(TRIAGE_TOOL, "{}").await;
    assert!(
        refreshed_out.contains("Verse mid-call actie")
            && refreshed_out.contains("urgentie:medium")
            && refreshed_out.contains("Actuele focusprojecten: tidewater.")
            && !refreshed_out.contains("| focusproject]"),
        "{refreshed_out}"
    );

    // Clearing all focus projects mid-call emits an explicit empty focus header
    // (both with threads present and when the index has zero open threads) so
    // Sol does not fall back to stale call-start focus projects.
    *active_triage_ctx.write().unwrap() =
        (Vec::new(), Some("gpt-6.1-terra|v2|refreshed".to_owned()));
    let cleared_focus_out = ctx_rig.call(TRIAGE_TOOL, "{}").await;
    assert!(
        cleared_focus_out.contains("Actuele focusprojecten: geen.")
            && !cleared_focus_out.contains("| focusproject]"),
        "{cleared_focus_out}"
    );
    store
        .save(&ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: Vec::new(),
        })
        .unwrap();
    let empty_cleared_focus_out = ctx_rig.call(TRIAGE_TOOL, "{}").await;
    assert!(
        empty_cleared_focus_out.contains("Actuele focusprojecten: geen.")
            && empty_cleared_focus_out.contains("0 open threads"),
        "{empty_cleared_focus_out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn pull_request_read_gh_fallback_only_runs_for_verified_github_com_prs() {
    use crate::index::{CACHE_VERSION, IndexedThread, PullRequestInfo, ThreadIndex};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);
    let dir = std::env::temp_dir().join(format!(
        "t3voice-host-pr-fallback-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let store = IndexStore::new(dir.join("thread-index.json"));
    store
        .save(&ThreadIndex {
            version: CACHE_VERSION,
            priorities: None,
            synced_at_epoch_secs: Some(1_700_000_000),
            threads: vec![
                IndexedThread {
                    pinned: None,
                    thread_id: "t-gh".into(),
                    project_id: None,
                    project_name: None,
                    title: "GitHub PR".into(),
                    status: "completed".into(),
                    updated_at: "2026-12-17T12:00:00Z".into(),
                    last_read_updated_at: Some("2026-12-17T12:00:00Z".into()),
                    waiting_for_input: false,
                    pending_question: None,
                    latest_run_status: None,
                    pull_requests: vec![PullRequestInfo {
                        number: 42,
                        state: Some("open".into()),
                        checks: None,
                        checks_unverified: true,
                        repository: Some("alex/t3-voice".into()),
                        host: Some("github.com".into()),
                    }],
                    last_message_snippet: None,
                    card: None,
                },
                IndexedThread {
                    pinned: None,
                    thread_id: "t-ghe".into(),
                    project_id: None,
                    project_name: None,
                    title: "Enterprise PR".into(),
                    status: "completed".into(),
                    updated_at: "2026-12-17T12:00:00Z".into(),
                    last_read_updated_at: Some("2026-12-17T12:00:00Z".into()),
                    waiting_for_input: false,
                    pending_question: None,
                    latest_run_status: None,
                    pull_requests: vec![PullRequestInfo {
                        number: 42,
                        state: Some("open".into()),
                        checks: None,
                        checks_unverified: true,
                        repository: Some("acme/internal".into()),
                        host: Some("ghe.corp.example".into()),
                    }],
                    last_message_snippet: None,
                    card: None,
                },
            ],
        })
        .unwrap();

    let server = FakeServer {
        gh_pr_checks: Mutex::new(HashMap::from([
            (
                ("alex/t3-voice".into(), 42),
                Ok(PullRequestStatus {
                    state: Some("open".into()),
                    checks: Some("passing".into()),
                    checks_incomplete: false,
                }),
            ),
            (
                ("acme/internal".into(), 42),
                Ok(PullRequestStatus {
                    state: Some("open".into()),
                    checks: Some("passing".into()),
                    checks_incomplete: false,
                }),
            ),
        ])),
        ..FakeServer::default()
    };
    let mut rig = rig_with(
        server,
        vec![(
            "pull_request_read",
            vec![Err(Error::Protocol(
                "pull_request_read requires a current thread".into(),
            ))],
        )],
        None,
        false,
    );
    rig.host = rig.host.with_index(Some(store), Vec::new());

    // Verified github.com PR uses the read-only gh fallback. Summary calls
    // return cleanly; `include: ["checks"]` marks the response as partial since
    // individual check runs are omitted.
    let gh_summary = rig
        .call(
            "pull_request_read",
            r#"{"repository": "alex/t3-voice", "number": 42}"#,
        )
        .await;
    let parsed_summary: Value = serde_json::from_str(&gh_summary).unwrap();
    assert_eq!(parsed_summary["checksState"], "passing");
    assert_eq!(parsed_summary["source"], "gh_fallback");
    assert!(parsed_summary.get("partial").is_none());

    let gh_checks = rig
        .call(
            "pull_request_read",
            r#"{"repository": "alex/t3-voice", "number": 42, "include": ["checks"]}"#,
        )
        .await;
    let parsed_checks: Value = serde_json::from_str(&gh_checks).unwrap();
    assert_eq!(parsed_checks["checksState"], "passing");
    assert_eq!(parsed_checks["source"], "gh_fallback");
    assert_eq!(parsed_checks["partial"], true);
    assert_eq!(parsed_checks["checksDetailOmitted"], true);

    // GitHub Enterprise PR MUST NOT query github.com via gh fallback.
    let ghe_res = rig
        .call(
            "pull_request_read",
            r#"{"repository": "acme/internal", "number": 42, "include": ["checks"]}"#,
        )
        .await;
    assert!(ghe_res.starts_with("FOUT:") && ghe_res.contains("requires a current thread"));

    // Requesting `diff`, cursor pagination, remote environment, or non-canonical `include` shapes MUST NOT fall back.
    for args in [
        r#"{"repository": "alex/t3-voice", "number": 42, "include": ["diff"]}"#,
        r#"{"repository": "alex/t3-voice", "number": 42, "include": null}"#,
        r#"{"repository": "alex/t3-voice", "number": 42, "include": []}"#,
        r#"{"repository": "alex/t3-voice", "number": 42, "include": ["checks", "checks"]}"#,
        r#"{"repository": "alex/t3-voice", "number": 42, "cursor": "next-page"}"#,
        r#"{"repository": "alex/t3-voice", "number": 42, "includeResolved": true}"#,
        r#"{"repository": "alex/t3-voice", "number": 42, "environmentId": "remote-env"}"#,
    ] {
        let res = rig.call("pull_request_read", args).await;
        assert!(
            res.starts_with("FOUT:") && res.contains("requires a current thread"),
            "{args}: {res}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn argument_tracing_is_on_only_for_exactly_one() {
    use std::ffi::OsStr;
    assert!(!trace_arguments_from(None));
    for off in ["", "0", "true", "yes", " 1", "1 ", "01", "2"] {
        assert!(!trace_arguments_from(Some(OsStr::new(off))), "{off:?}");
    }
    assert!(trace_arguments_from(Some(OsStr::new("1"))));
}

#[test]
fn traced_arguments_hide_recognised_secrets() {
    let synthetic_key = "sk-proj-SyntheticKeyValue0123456789abcdef";
    let arguments = json!({
        "message": format!("gebruik {synthetic_key} voor de test"),
        "note": "password=SyntheticPassword42",
        "threadId": "thread-synthetic-1",
    });
    let shown = traced_arguments(arguments.as_object().unwrap());
    assert!(
        !shown.contains("SyntheticKeyValue0123456789abcdef"),
        "{shown}"
    );
    assert!(!shown.contains("SyntheticPassword42"), "{shown}");
    assert!(shown.contains("thread-synthetic-1"), "{shown}");
}

#[test]
fn the_trace_warning_shows_no_values() {
    assert!(TRACE_ARGS_WARNING.contains("T3VOICE_TRACE_ARGS=1"));
    assert!(!TRACE_ARGS_WARNING.contains('{'));
}

#[tokio::test]
async fn non_dutch_locales_render_localized_markers_confirmation_and_followup() {
    for locale in [t3voice_core::Locale::En, t3voice_core::Locale::Ja] {
        // 1. Confirmation needed uses localized marker and action description.
        let mut confirm_rig = rig_with_policy(
            FakeServer::default(),
            vec![("t3_project_delete", vec![Ok("{\"done\":true}".into())])],
            Some(0.2),
            HostPolicy {
                dry_run: false,
                all_tools: true,
            },
        );
        confirm_rig.host = confirm_rig.host.with_locale(locale);
        let confirm = confirm_rig
            .call("t3_project_delete", r#"{"id":"Webshop"}"#)
            .await;
        assert!(
            confirm.starts_with(t3voice_core::t(locale, "host.marker.confirm")),
            "{locale}: {confirm}"
        );
        assert!(confirm.contains("Webshop"), "{locale}: {confirm}");

        // 2. Dry-run uses localized dry-run marker.
        let mut dry_rig = rig_with_policy(
            FakeServer::default(),
            vec![("t3_thread_interrupt", vec![Ok("{}".into())])],
            None,
            HostPolicy {
                dry_run: true,
                all_tools: false,
            },
        );
        dry_rig.host = dry_rig.host.with_locale(locale);
        let dry = dry_rig.call("t3_thread_interrupt", "{}").await;
        assert!(
            dry.starts_with(t3voice_core::t(locale, "host.marker.dry_run")),
            "{locale}: {dry}"
        );

        // 3. Offline error uses localized error marker.
        let mut err_rig = rig_with(
            FakeServer {
                offline: true,
                ..FakeServer::default()
            },
            vec![],
            None,
            false,
        );
        err_rig.host = err_rig.host.with_locale(locale);
        let err = err_rig.call("t3_project_list", "{}").await;
        assert!(
            err.starts_with(t3voice_core::t(locale, "host.marker.error")),
            "{locale}: {err}"
        );
    }
}
