//! The background `gpt-6-luna` summarizer against a local HTTP mock and against
//! `tools/mock_openai.py`.

use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use t3voice_core::Error;
use t3voice_live::{OpenAiSummarizer, SummaryUrgency, ThreadSummarizer, ThreadSummaryInput};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::task::JoinHandle;

const KEY: &str = "test-key-not-real";

fn input(title: &str) -> ThreadSummaryInput {
    ThreadSummaryInput {
        title: title.into(),
        project: Some("T3 Voice".into()),
        status: "running".into(),
        latest_run_status: None,
        waiting_for_input: false,
        pending_question: None,
        open_prs: Vec::new(),
        last_message_snippet: Some("Bezig met tests".into()),
    }
}

async fn read_request(stream: &mut TcpStream) -> (String, Value) {
    let mut data = Vec::new();
    loop {
        stream.read_buf(&mut data).await.unwrap();
        let text = String::from_utf8_lossy(&data);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let head = head.to_lowercase();
        let length: usize = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        if body.len() >= length {
            return (head, serde_json::from_str(&body[..length]).unwrap());
        }
    }
}

async fn serve(
    responses: Vec<(u16, Value)>,
) -> (OpenAiSummarizer, JoinHandle<Vec<(String, Value)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut requests = Vec::new();
        for (status, body) in responses {
            requests.push(read_request(&mut stream).await);
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    (OpenAiSummarizer::new(KEY.into(), base), server)
}

#[tokio::test]
async fn summarizes_thread_over_responses_endpoint() {
    let card = json!({
        "goal": "Bouw thread-index",
        "state": "Wacht op antwoord",
        "action_for_owner": "Kies optie A of B",
        "waiting_for_answer": true,
        "ready_for_review_or_settle": false,
        "urgency": "high",
        "reason": "Open vraag blokkeert voortgang"
    })
    .to_string();
    let (summarizer, server) = serve(vec![(
        200,
        json!({
            "id": "resp_1",
            "object": "response",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": card }]
            }]
        }),
    )])
    .await;

    let mut req = input(
        r#"PR 2 {"user":"a","password":"titleJsonSecret999"} password: "multi word titleQuoted111" password: ``multi ` titleBacktick11`` {\"password\":\"titlePrefix\\\"titleEscapedSuffix22\"}"#,
    );
    req.project = Some(
        r#"Project {"api_key":"projJsonSecret777"} token="multi word projQuoted222" Cookie: theme=dark; session=projSession99"#
            .into(),
    );
    req.waiting_for_input = true;
    req.pending_question = Some("Optie A of B?".into());
    req.last_message_snippet = Some(r#"{"user":"a","password":"snippetJsonSecret888"}"#.into());

    let summary = summarizer.summarize(&req).await.unwrap();
    assert_eq!(summary.goal, "Bouw thread-index");
    assert_eq!(summary.state, "Wacht op antwoord");
    assert!(summary.waiting_for_answer);
    assert!(!summary.ready_for_review_or_settle);
    assert_eq!(
        summary.action_for_owner.as_deref(),
        Some("Kies optie A of B")
    );
    assert_eq!(summary.urgency, SummaryUrgency::High);

    let requests = server.await.unwrap();
    let (head, body) = &requests[0];
    assert!(head.starts_with("post /v1/responses http/1.1"));
    assert!(head.contains(&format!("authorization: bearer {KEY}")));
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(body["text"]["format"]["type"], "json_schema");
    assert_eq!(body["text"]["format"]["strict"], true);
    let sent_prompt = body["input"].as_str().unwrap();
    for forbidden in [
        "titleJsonSecret999",
        "titleQuoted111",
        "titleBacktick11",
        "titlePrefix",
        "titleEscapedSuffix22",
        "projJsonSecret777",
        "projQuoted222",
        "projSession99",
        "snippetJsonSecret888",
    ] {
        assert!(
            !sent_prompt.contains(forbidden),
            "leaked {forbidden} in prompt: {sent_prompt}"
        );
    }
    assert!(!sent_prompt.contains("Laatste bericht:"));
}

#[tokio::test]
async fn errors_never_echo_the_api_key() {
    let error = |code: &str| json!({ "error": { "code": code, "type": "x", "message": format!("Bad key {KEY}") } });
    let (summarizer, _server) = serve(vec![
        (401, error("invalid_api_key")),
        (500, error("server_error")),
        (200, json!({ "output": [] })),
    ])
    .await;

    let errors = [
        summarizer.summarize(&input("a")).await.unwrap_err(),
        summarizer.summarize(&input("b")).await.unwrap_err(),
        summarizer.summarize(&input("c")).await.unwrap_err(),
    ];
    assert!(matches!(&errors[0], Error::AuthRequired(m) if m.contains("invalid_api_key")));
    assert!(matches!(&errors[1], Error::Other(m) if m.contains("500")));
    assert!(matches!(&errors[2], Error::Protocol(_)));
    assert!(errors.iter().all(|e| !e.to_string().contains(KEY)));
}

#[tokio::test]
async fn concurrency_is_capped_at_the_configured_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));

    let in_flight_srv = in_flight.clone();
    let max_srv = max_in_flight.clone();
    let server = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let in_flight = in_flight_srv.clone();
            let max_in_flight = max_srv.clone();
            tasks.push(tokio::spawn(async move {
                let _ = read_request(&mut stream).await;
                let active = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                max_in_flight.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                let card = json!({
                    "goal": "G",
                    "state": "S",
                    "action_for_owner": null,
                    "waiting_for_answer": false,
                    "ready_for_review_or_settle": false,
                    "urgency": "low",
                    "reason": "R"
                })
                .to_string();
                let body = json!({
                    "output": [{
                        "type": "message",
                        "content": [{ "type": "output_text", "text": card }]
                    }]
                })
                .to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    });

    let summarizer = Arc::new(OpenAiSummarizer::with_max_concurrency(KEY.into(), base, 3));
    let mut handles = Vec::new();
    for i in 0..6 {
        let s = summarizer.clone();
        handles.push(tokio::spawn(async move {
            s.summarize(&input(&format!("T{i}"))).await
        }));
    }
    for handle in handles {
        handle.await.unwrap().unwrap();
    }
    server.await.unwrap();
    assert!(max_in_flight.load(Ordering::SeqCst) <= 3);
}

#[tokio::test]
async fn works_end_to_end_against_mock_openai_py() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let script = repo_root.join("tools/mock_openai.py");

    let mut child = Command::new("python3")
        .arg(&script)
        .arg("--responses-count")
        .arg("2")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("python3 mock_openai.py");

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut port_line = String::new();
    reader.read_line(&mut port_line).await.unwrap();
    let port: u16 = port_line
        .trim()
        .strip_prefix("PORT ")
        .expect("PORT line")
        .parse()
        .unwrap();

    let summarizer = OpenAiSummarizer::new(
        "mock-key-not-a-secret".into(),
        format!("http://127.0.0.1:{port}"),
    );

    let mut waiting = input("Auth refactor");
    waiting.waiting_for_input = true;
    waiting.pending_question = Some("OAuth of API key?".into());
    let card_a = summarizer.summarize(&waiting).await.unwrap();
    assert_eq!(card_a.urgency, SummaryUrgency::High);
    assert!(card_a.waiting_for_answer);
    assert!(!card_a.ready_for_review_or_settle);
    assert!(card_a.action_for_owner.is_some());

    let mut pr_ready = input("UI polish");
    pr_ready.status = "completed".into();
    pr_ready.open_prs = vec!["#99 (open)".into()];
    let card_b = summarizer.summarize(&pr_ready).await.unwrap();
    assert_eq!(card_b.urgency, SummaryUrgency::Medium);
    assert!(!card_b.waiting_for_answer);
    assert!(card_b.ready_for_review_or_settle);
    assert!(card_b.action_for_owner.is_some());

    let mut rest = String::new();
    reader.read_to_string(&mut rest).await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(status.success(), "mock_openai.py failed: {rest}");
    let report: Value = serde_json::from_str(&rest).unwrap();
    assert_eq!(report["responses_requests"], 2);
    assert_eq!(
        report["responses_models"],
        json!(["gpt-6-luna", "gpt-6-luna"])
    );
    assert_eq!(report["responses_with_memory"], 0);
    assert_eq!(report["problems"], json!([]));
}

#[tokio::test]
async fn model_override_and_memory_context_work_against_mock_openai_py() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let script = repo_root.join("tools/mock_openai.py");

    let mut child = Command::new("python3")
        .arg(&script)
        .arg("--responses-count")
        .arg("8")
        .arg("--expect-responses-model")
        .arg("gpt-6.1-terra")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("python3 mock_openai.py");

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut port_line = String::new();
    reader.read_line(&mut port_line).await.unwrap();
    let port: u16 = port_line
        .trim()
        .strip_prefix("PORT ")
        .expect("PORT line")
        .parse()
        .unwrap();

    let summarizer = OpenAiSummarizer::new(
        "mock-key-not-a-secret".into(),
        format!("http://127.0.0.1:{port}"),
    )
    .with_model("gpt-6.1-terra")
    .with_memory_context(Some(
        "Werk: Big Blue Copperleaf!, QRT/Sparrow, tidewater.\nFocus: Q4 QRT-retourflow en tidewater-pilot."
            .into(),
    ));

    let mut urgent = input("Syncasso/KvK verstreken betaaltermijn");
    urgent.status = "completed".into();
    let card_a = summarizer.summarize(&urgent).await.unwrap();
    assert_eq!(card_a.urgency, SummaryUrgency::High);
    assert!(!card_a.waiting_for_answer);
    assert!(card_a.action_for_owner.is_some());

    let mut done_low = input("REWE boodschappen");
    done_low.status = "completed".into();
    let card_b = summarizer.summarize(&done_low).await.unwrap();
    assert_eq!(card_b.urgency, SummaryUrgency::Low);
    assert!(!card_b.ready_for_review_or_settle);
    assert!(card_b.action_for_owner.is_none());

    let mut hobby_failing = input("Antique Photo Restoration prototype");
    hobby_failing.project = Some("Hobby".into());
    hobby_failing.status = "completed".into();
    hobby_failing.open_prs = vec!["#3 (open, checks: failing)".into()];
    let card_c = summarizer.summarize(&hobby_failing).await.unwrap();
    assert_eq!(card_c.urgency, SummaryUrgency::Low);

    let mut private_q = input("Privévraag over fotoalbum");
    private_q.project = Some("Privé".into());
    private_q.waiting_for_input = true;
    private_q.pending_question = Some("Welke omslagkleur?".into());
    let card_d = summarizer.summarize(&private_q).await.unwrap();
    assert_eq!(card_d.urgency, SummaryUrgency::Low);
    assert!(card_d.waiting_for_answer);

    let mut non_urgent_visum = input("Visum afgerond, niet-urgent, geen actie");
    non_urgent_visum.status = "completed".into();
    let card_e = summarizer.summarize(&non_urgent_visum).await.unwrap();
    assert_eq!(card_e.urgency, SummaryUrgency::Low);
    assert!(card_e.action_for_owner.is_none());

    let mut private_today = input("Privéafspraak vandaag");
    private_today.project = None;
    private_today.status = "completed".into();
    let card_f = summarizer.summarize(&private_today).await.unwrap();
    assert_eq!(card_f.urgency, SummaryUrgency::Low);

    let mut routine_q = input("Routinebesluit");
    routine_q.project = Some("tidewater".into());
    routine_q.waiting_for_input = true;
    routine_q.pending_question = Some("Welk ontwerp?".into());
    let card_g = summarizer.summarize(&routine_q).await.unwrap();
    assert_eq!(card_g.urgency, SummaryUrgency::Medium);
    assert!(card_g.waiting_for_answer);

    let mut running_pr_ready = input("Checkout PR klaar voor review");
    running_pr_ready.project = Some("Klantwerk".into());
    running_pr_ready.status = "running".into();
    running_pr_ready.open_prs = vec!["#17 (open, checks: passing)".into()];
    let card_h = summarizer.summarize(&running_pr_ready).await.unwrap();
    assert_eq!(card_h.urgency, SummaryUrgency::Medium);
    assert!(card_h.ready_for_review_or_settle);

    let mut rest = String::new();
    reader.read_to_string(&mut rest).await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(status.success(), "mock_openai.py failed: {rest}");
    let report: Value = serde_json::from_str(&rest).unwrap();
    assert_eq!(report["responses_requests"], 8);
    assert_eq!(
        report["responses_models"],
        json!([
            "gpt-6.1-terra",
            "gpt-6.1-terra",
            "gpt-6.1-terra",
            "gpt-6.1-terra",
            "gpt-6.1-terra",
            "gpt-6.1-terra",
            "gpt-6.1-terra",
            "gpt-6.1-terra"
        ])
    );
    assert_eq!(report["responses_with_memory"], 8);
    assert_eq!(report["problems"], json!([]));
}
