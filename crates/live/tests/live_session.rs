//! The whole session against a local mock of the Live WebSocket. No network, no
//! key, no audio device.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use t3voice_core::{Speaker, ToolCall, ToolHost, ToolSpec, Update, UpdateSink};
use t3voice_live::{AudioMode, Backend, CallEvent, IdlePolicy, LiveCall, LiveConfig};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const KEY: &str = "test-key-not-real";
const PATIENCE: Duration = Duration::from_secs(5);

// ----------------------------------------------------------------- harness

struct Server {
    listener: TcpListener,
    url: String,
}

impl Server {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/v1/live/sessions", listener.local_addr().unwrap());
        Self { listener, url }
    }

    /// Accepts the client and returns it with its first message.
    async fn accept(&self) -> (Peer, Value) {
        let (stream, _) = self.listener.accept().await.unwrap();
        let mut request = [0; 2048];
        let count = stream.peek(&mut request).await.unwrap();
        let request = String::from_utf8_lossy(&request[..count]).to_lowercase();
        assert!(request.starts_with("get /v1/live/sessions http/1.1"));
        assert!(request.contains(&format!("authorization: bearer {KEY}")));
        let socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut peer = Peer { socket, audio: 0 };
        let first = peer.next().await.unwrap();
        (peer, first)
    }

    async fn start(&self) -> Peer {
        let (mut peer, first) = self.accept().await;
        assert_eq!(first["type"], "session.start");
        peer.send(started()).await;
        peer
    }
}

fn started() -> Value {
    json!({ "type": "session.started", "event_id": "e1", "session": { "id": "live_1" } })
}

struct Peer {
    socket: WebSocketStream<TcpStream>,
    /// Audio bytes received so far.
    audio: usize,
}

impl Peer {
    async fn send(&mut self, event: Value) {
        self.socket
            .send(Message::text(event.to_string()))
            .await
            .unwrap();
    }

    /// Any event, audio included. `None` once the client has gone.
    async fn next(&mut self) -> Option<Value> {
        loop {
            let message = timeout(PATIENCE, self.socket.next()).await.expect("event");
            match message {
                Some(Ok(Message::Text(text))) => return Some(serde_json::from_str(&text).unwrap()),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return None,
            }
        }
    }

    /// The next event that is not audio; audio is checked and counted.
    async fn command(&mut self) -> Value {
        loop {
            let event = self.next().await.expect("client still connected");
            if event["type"] != "session.input_audio.append" {
                return event;
            }
            let bytes = STANDARD.decode(event["audio"].as_str().unwrap()).unwrap();
            assert!(!bytes.is_empty() && bytes.len() % 2 == 0);
            self.audio += bytes.len();
        }
    }

    async fn finish(&mut self, seconds: u64) {
        assert_eq!(self.command().await["type"], "session.close");
        self.send(json!({
            "type": "session.closed", "event_id": "e9", "reason": "close_requested",
            "session": { "id": "live_1" }, "usage": { "seconds": seconds },
        }))
        .await;
    }

    async fn user_says(&mut self, text: &str, start_ms: u64) {
        self.send(json!({
            "type": "session.input_transcript.delta", "event_id": "t",
            "delta": text, "start_ms": start_ms, "end_ms": start_ms + 200,
        }))
        .await;
    }

    async fn speak(&mut self, seconds: usize) {
        let audio = STANDARD.encode(500i16.to_le_bytes().repeat(24_000 * seconds));
        self.send(json!({ "type": "session.output_audio.delta", "delta": audio }))
            .await;
    }

    /// A nested Responses event of delegation `del_1`.
    async fn backend(&mut self, event: Value) {
        self.send(json!({
            "type": "response.event", "event_id": "r", "delegation_id": "del_1", "event": event,
        }))
        .await;
    }

    async fn created(&mut self, id: &str) {
        self.backend(json!({ "type": "response.created", "response": snapshot(id) }))
            .await;
    }

    async fn function_call(&mut self, call_id: &str, name: &str) {
        self.backend(json!({
            "type": "response.output_item.done", "output_index": 0, "sequence_number": 3,
            "item": {
                "id": "fc_1", "type": "function_call", "status": "completed",
                "call_id": call_id, "name": name, "arguments": r#"{"q":"secret-argument"}"#,
            },
        }))
        .await;
    }

    async fn completed(&mut self, id: &str) {
        self.backend(json!({ "type": "response.completed", "response": snapshot(id) }))
            .await;
    }

    async fn expect_output(&mut self, call_id: &str, output: &str) {
        let event = self.command().await;
        assert_eq!(event["type"], "response.item.create");
        assert!(event["event_id"].is_string());
        assert_eq!(
            event["item"],
            json!({ "type": "function_call_output", "call_id": call_id, "output": output })
        );
    }

    async fn expect_continue(&mut self) {
        let event = self.command().await;
        assert_eq!(event["type"], "response.create");
        assert_eq!(event.as_object().unwrap().len(), 2, "type and event_id");
    }

    /// Nothing but audio for a while.
    async fn expect_quiet(&mut self) {
        let event = timeout(Duration::from_millis(200), self.command()).await;
        assert!(event.is_err(), "unexpected {event:?}");
    }

    async fn delegate(&mut self, id: &str) {
        self.send(json!({
            "type": "session.delegation.created", "event_id": "d", "offset_ms": 900,
            "delegation": {
                "id": id, "type": "delegation", "target": "responses", "response_id": "resp_1",
            },
        }))
        .await;
    }
}

/// Lifecycle snapshots never contain the output.
fn snapshot(id: &str) -> Value {
    json!({ "id": id, "output": [], "tools": [], "instructions": null, "usage": null })
}

/// Keeps every call and sink. A call to a tool with a gate returns once the
/// test opens it; every other call returns at once.
#[derive(Default)]
struct Host {
    updates: Vec<Update>,
    gates: HashMap<&'static str, Semaphore>,
    seen: Mutex<Vec<(ToolCall, Arc<dyn UpdateSink>)>>,
}

impl Host {
    fn gated<const N: usize>(names: [&'static str; N]) -> Arc<Self> {
        Arc::new(Self {
            gates: names.map(|name| (name, Semaphore::new(0))).into(),
            ..Self::default()
        })
    }

    fn open(&self, name: &str) {
        self.gates[name].add_permits(1);
    }

    fn sink(&self) -> Arc<dyn UpdateSink> {
        self.seen.lock().unwrap().last().unwrap().1.clone()
    }

    async fn called(&self, times: usize) {
        while self.seen.lock().unwrap().len() < times {
            sleep(Duration::from_millis(5)).await;
        }
    }
}

#[async_trait]
impl ToolHost for Host {
    async fn call(&self, call: ToolCall, sink: Arc<dyn UpdateSink>) -> String {
        for update in &self.updates {
            sink.send(None, update.clone());
        }
        let name = call.name.clone();
        self.seen.lock().unwrap().push((call, sink));
        if let Some(gate) = self.gates.get(name.as_str()) {
            gate.acquire().await.unwrap().forget();
        }
        assert_ne!(name, "broken", "a host that panics");
        format!("result of {name}")
    }
}

struct Events(UnboundedReceiver<CallEvent>);

impl Events {
    async fn next(&mut self) -> CallEvent {
        timeout(PATIENCE, self.0.recv())
            .await
            .expect("event in time")
            .expect("no events after the end")
    }

    async fn until(&mut self, wanted: impl Fn(&CallEvent) -> bool) -> Vec<CallEvent> {
        let mut seen = Vec::new();
        loop {
            let event = self.next().await;
            assert!(!format!("{event:?}").contains(KEY));
            let done = wanted(&event);
            seen.push(event);
            if done {
                return seen;
            }
        }
    }

    /// Everything up to and including `Closed`, which must be the last event.
    async fn rest(&mut self) -> Vec<CallEvent> {
        let seen = self
            .until(|event| matches!(event, CallEvent::Closed { .. }))
            .await;
        let after = timeout(PATIENCE, self.0.recv())
            .await
            .expect("channel ends");
        assert_eq!(after, None, "nothing follows Closed");
        seen
    }
}

fn config(url: &str) -> LiveConfig {
    LiveConfig {
        api_key: KEY.into(),
        url: url.into(),
        model: "gpt-live-1.1".into(),
        voice: "marin".into(),
        instructions: "Wees kort.".into(),
        greeting: None,
        initial_thinking: None,
        initial_thinking_expires_at: None,
        backend: Backend {
            model: "gpt-6-luna".into(),
            instructions: "Gebruik de tools.".into(),
            tools: vec![ToolSpec {
                name: "lookup".into(),
                description: "Zoekt iets op.".into(),
                parameters: json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
            }],
            reasoning_effort: None,
            service_tier: None,
        },
        audio: AudioMode::Null,
        idle: None,
        locale: t3voice_core::Locale::En,
    }
}

fn call(url: &str, host: &Arc<Host>) -> (LiveCall, Events) {
    let (tx, rx) = unbounded_channel();
    let call = LiveCall::start(&Handle::current(), config(url), host.clone(), tx);
    (call, Events(rx))
}

fn closed(reason: &str, seconds: Option<u64>, confirmed: bool) -> CallEvent {
    CallEvent::Closed {
        reason: reason.into(),
        seconds,
        confirmed,
    }
}

// ------------------------------------------------------------------- tests

#[tokio::test]
async fn a_complete_call_follows_the_documented_sequence() {
    let server = Server::new().await;
    let host = Arc::new(Host {
        updates: vec![
            Update::Thinking("Ik zoek het op.".into()),
            Update::Commentary("De build is groen.".into()),
        ],
        ..Host::default()
    });
    let (tx, rx) = unbounded_channel();
    let mut events = Events(rx);
    let mut config = config(&server.url);
    config.greeting = Some("Begroet de gebruiker nu.".into());
    config.backend.reasoning_effort = Some("low".into());
    config.backend.service_tier = Some("priority".into());
    let call = LiveCall::start(&Handle::current(), config, host.clone(), tx);

    let (mut peer, first) = server.accept().await;
    assert!(first["event_id"].is_string());
    assert_eq!(first["type"], "session.start");
    assert_eq!(
        first["session"],
        json!({
            "model": "gpt-live-1.1",
            "instructions": "Wees kort.",
            "audio": {
                "format": { "type": "audio/pcm", "rate": 24000 },
                "output": { "voice": "marin" },
            },
            "delegation": {
                "type": "responses",
                "responses": {
                    "model": "gpt-6-luna",
                    "instructions": "Gebruik de tools.",
                    "tools": [{
                        "type": "function",
                        "name": "lookup",
                        "description": "Zoekt iets op.",
                        "parameters": {
                            "type": "object", "properties": { "q": { "type": "string" } },
                        },
                        "strict": false,
                    }],
                    "tool_choice": "auto",
                    "parallel_tool_calls": true,
                    "reasoning": { "effort": "low" },
                    "service_tier": "priority",
                },
            },
            "input": [{
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "Begroet de gebruiker nu." }],
            }],
        })
    );
    assert!(
        timeout(Duration::from_millis(150), peer.next())
            .await
            .is_err(),
        "nothing is sent before session.started"
    );
    peer.send(started()).await;
    peer.user_says("Is de", 100).await;
    peer.user_says(" build groen?", 300).await;
    peer.speak(1).await;
    peer.send(json!({
        "type": "session.output_transcript.delta", "event_id": "o",
        "delta": "Ik kijk even.", "start_ms": 600, "end_ms": 900,
    }))
    .await;
    peer.send(json!({ "type": "info", "event_id": "i", "code": "x", "message": "y" }))
        .await;
    for seconds in [3, 5] {
        peer.send(json!({
            "type": "session.usage.updated", "event_id": "u", "usage": { "seconds": seconds },
        }))
        .await;
    }
    peer.delegate("del_1").await;
    peer.created("resp_1").await;
    peer.backend(json!({ "type": "response.output_text.delta", "delta": "x" }))
        .await;
    peer.function_call("call_1", "lookup").await;

    // What the host sends while it works goes out before its result.
    let thinking = peer.command().await;
    assert_eq!(thinking["type"], "session.thinking.append");
    assert_eq!(thinking.get("delegation_id"), Some(&Value::Null));
    assert_eq!(thinking["content"], "Ik zoek het op.");
    let commentary = peer.command().await;
    assert_eq!(commentary["type"], "session.commentary.append");
    assert_eq!(commentary["content"], "De build is groen.");
    assert_ne!(thinking["event_id"], commentary["event_id"]);
    peer.send(json!({
        "type": "session.commentary.appended", "event_id": "a",
        "client_event_id": commentary["event_id"], "start_ms": 1, "end_ms": 2,
    }))
    .await;
    peer.expect_output("call_1", "result of lookup").await;
    peer.expect_quiet().await;
    let mut response = snapshot("resp_1");
    response["usage"] = json!({
        "input_tokens": 120,
        "output_tokens": 8,
        "total_tokens": 128,
        "input_tokens_details": { "cached_tokens": 90 },
    });
    peer.backend(json!({ "type": "response.completed", "response": response }))
        .await;
    peer.expect_continue().await;
    peer.expect_quiet().await;
    assert!(peer.audio > 0, "audio flows all the while");

    {
        let seen = host.seen.lock().unwrap();
        let call = &seen[0].0;
        assert_eq!(call.delegation_id.as_deref(), Some("del_1"));
        assert_eq!(call.call_id, "call_1");
        assert_eq!(call.name, "lookup");
        assert_eq!(call.arguments, r#"{"q":"secret-argument"}"#);
        assert_eq!(call.transcript.len(), 3);
        assert_eq!(call.transcript[1].text, " build groen?");
        assert_eq!(call.transcript[2].speaker, Speaker::Assistant);
    }

    // The continuation calls another tool; the one after that only answers.
    peer.created("resp_2").await;
    peer.function_call("call_2", "lookup").await;
    assert_eq!(peer.command().await["type"], "session.thinking.append");
    assert_eq!(peer.command().await["type"], "session.commentary.append");
    peer.expect_output("call_2", "result of lookup").await;
    peer.completed("resp_2").await;
    peer.expect_continue().await;
    peer.created("resp_3").await;
    peer.backend(json!({
        "type": "response.output_item.done",
        "item": { "id": "msg_1", "type": "message", "role": "assistant", "content": [] },
    }))
    .await;
    peer.completed("resp_3").await;
    peer.expect_quiet().await;

    // Long after the tool returned. An id is never passed on: only those of
    // client delegations are accepted.
    for id in [None, Some("del_1")] {
        host.sink().send(id, Update::Commentary("Laat.".into()));
        let late = peer.command().await;
        assert_eq!(late["type"], "session.commentary.append");
        assert_eq!(late["content"], "Laat.");
        assert_eq!(late.get("delegation_id"), Some(&Value::Null));
    }

    call.stop();
    peer.finish(7).await;
    let seen = events.rest().await;
    assert_eq!(seen[0], CallEvent::Connecting);
    assert_eq!(
        seen[1],
        CallEvent::Started {
            session_id: "live_1".into()
        }
    );
    for expected in [
        CallEvent::Speaking(true),
        CallEvent::Usage { seconds: 3 },
        CallEvent::Usage { seconds: 5 },
        CallEvent::Delegated {
            delegation_id: "del_1".into(),
        },
        CallEvent::ToolStarted {
            name: "lookup".into(),
            thread_id: None,
            environment_id: None,
        },
        CallEvent::ToolFinished {
            name: "lookup".into(),
        },
        CallEvent::BackendUsage {
            input_tokens: 120,
            output_tokens: 8,
            cached_tokens: 90,
        },
        CallEvent::Speaking(false),
    ] {
        assert!(seen.contains(&expected), "{expected:?} in {seen:?}");
    }
    assert!(!seen.iter().any(|e| matches!(e, CallEvent::Error(_))));
    assert_eq!(seen.last(), Some(&closed("close_requested", Some(7), true)));
}

#[tokio::test]
async fn parallel_calls_give_two_outputs_and_one_continuation() {
    let server = Server::new().await;
    let host = Host::gated(["first", "second"]);
    let (call, mut events) = call(&server.url, &host);
    let mut peer = server.start().await;
    peer.created("resp_1").await;
    peer.function_call("call_1", "first").await;
    peer.function_call("call_2", "second").await;
    // Delivered twice: still run once.
    peer.function_call("call_2", "second").await;
    peer.completed("resp_1").await;
    timeout(PATIENCE, host.called(2))
        .await
        .expect("both run at the same time");
    peer.expect_quiet().await;
    host.open("second");
    peer.expect_output("call_2", "result of second").await;
    peer.expect_quiet().await;
    host.open("first");
    peer.expect_output("call_1", "result of first").await;
    peer.expect_continue().await;
    peer.expect_quiet().await;
    assert_eq!(host.seen.lock().unwrap().len(), 2);
    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn a_failed_or_incomplete_response_is_continued_after_its_calls() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    peer.created("resp_1").await;
    peer.function_call("call_1", "broken").await;
    peer.expect_output("call_1", "Error: the tool stopped unexpectedly.")
        .await;
    let mut incomplete = snapshot("resp_1");
    incomplete["usage"] = json!({
        "input_tokens": 50,
        "output_tokens": 4,
        "input_tokens_details": { "cached_tokens": 25 },
    });
    peer.backend(json!({ "type": "response.incomplete", "response": incomplete }))
        .await;
    // Duplicate terminal event for the same response must not double-count usage.
    peer.backend(json!({ "type": "response.incomplete", "response": incomplete }))
        .await;
    peer.expect_continue().await;

    peer.created("resp_2").await;
    peer.function_call("call_2", "lookup").await;
    peer.expect_output("call_2", "result of lookup").await;
    let mut failed = snapshot("resp_2");
    failed["usage"] = json!({
        "input_tokens": 60,
        "output_tokens": 0,
        "input_tokens_details": { "cached_tokens": 30 },
    });
    failed["error"] = json!({ "code": "server_error", "message": format!("Broke on {KEY}.") });
    peer.backend(json!({ "type": "response.failed", "response": failed }))
        .await;
    peer.expect_continue().await;
    let seen = events.until(|e| matches!(e, CallEvent::Error(_))).await;
    assert!(matches!(seen.last(), Some(CallEvent::Error(m)) if m.contains("server_error")));
    for expected in [
        CallEvent::BackendUsage {
            input_tokens: 50,
            output_tokens: 4,
            cached_tokens: 25,
        },
        CallEvent::BackendUsage {
            input_tokens: 60,
            output_tokens: 0,
            cached_tokens: 30,
        },
    ] {
        assert_eq!(
            seen.iter().filter(|event| **event == expected).count(),
            1,
            "{expected:?} in {seen:?}"
        );
    }

    peer.backend(json!({ "type": "error", "code": "rate_limit_exceeded", "message": "Slow." }))
        .await;
    let seen = events.until(|e| matches!(e, CallEvent::Error(_))).await;
    assert!(matches!(seen.last(), Some(CallEvent::Error(m)) if m.contains("rate_limit_exceeded")));
    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn rejected_backend_settings_do_not_end_the_call() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let (mut peer, first) = server.accept().await;
    let rejection = |message: &str| {
        json!({
            "type": "error", "event_id": "x",
            "error": {
                "type": "invalid_request_error", "code": "responses_validation_failed",
                "message": message, "client_event_id": first["event_id"],
            },
        })
    };
    // The order relative to `session.started` is not documented.
    peer.send(rejection("Early.")).await;
    peer.send(started()).await;
    peer.send(rejection("Late.")).await;
    let seen = events
        .until(|e| matches!(e, CallEvent::Error(m) if m.contains("Late.")))
        .await;
    assert!(matches!(&seen[1], CallEvent::Error(m)
        if m.contains("responses_validation_failed") && m.contains("Early.")));
    assert!(matches!(seen[2], CallEvent::Started { .. }));

    peer.created("resp_1").await;
    peer.function_call("call_1", "lookup").await;
    peer.expect_output("call_1", "result of lookup").await;
    call.stop();
    peer.finish(1).await;
    assert_eq!(
        events.rest().await.last(),
        Some(&closed("close_requested", Some(1), true))
    );
}

#[tokio::test]
async fn silence_is_paced_in_real_time() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    let began = Instant::now();
    while began.elapsed() < Duration::from_millis(1000) {
        assert_eq!(
            peer.next().await.unwrap()["type"],
            "session.input_audio.append"
        );
        peer.audio += 960;
    }
    let milliseconds = peer.audio / 48;
    assert!((800..=1200).contains(&milliseconds), "{milliseconds} ms");
    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn long_commentary_is_split_and_rejections_surface() {
    let text = "Alle tests in deze module zijn geslaagd. ".repeat(100);
    let server = Server::new().await;
    let host = Arc::new(Host {
        updates: vec![
            Update::Commentary(text.clone()),
            Update::Thinking(String::new()),
        ],
        ..Host::default()
    });
    let (call, mut events) = call(&server.url, &host);
    let mut peer = server.start().await;
    peer.function_call("call_1", "lookup").await;

    let mut pieces = Vec::new();
    let mut ids = Vec::new();
    loop {
        let event = peer.command().await;
        assert_eq!(event.get("delegation_id"), Some(&Value::Null));
        ids.push(event["event_id"].as_str().unwrap().to_owned());
        if event["type"] == "session.thinking.append" {
            assert_eq!(event["content"], "", "cancels the acknowledgement");
            break;
        }
        pieces.push(event["content"].as_str().unwrap().to_owned());
    }
    peer.expect_output("call_1", "result of lookup").await;
    assert!(pieces.len() > 1);
    assert!(pieces.iter().all(|piece| piece.ends_with("geslaagd.")));
    assert_eq!(pieces.join(" "), text.trim());
    let count = ids.len();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), count, "event ids are unique");

    peer.send(json!({
        "type": "error", "event_id": "x",
        "error": {
            "type": "invalid_request_error", "code": "content_too_long",
            "message": format!("Rejected for {KEY}."), "client_event_id": ids[0],
        },
    }))
    .await;
    let seen = events.until(|e| matches!(e, CallEvent::Error(_))).await;
    let Some(CallEvent::Error(message)) = seen.last() else {
        unreachable!()
    };
    assert!(message.contains("rejected") && message.contains("content_too_long"));
    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn updates_and_results_after_stop_and_after_the_end_are_dropped() {
    let server = Server::new().await;
    let host = Host::gated(["first", "second"]);
    let (call, mut events) = call(&server.url, &host);
    let mut peer = server.start().await;
    peer.created("resp_1").await;
    peer.function_call("call_1", "first").await;
    peer.function_call("call_2", "second").await;
    let started = |e: &CallEvent| matches!(e, CallEvent::ToolStarted { .. });
    events.until(started).await;
    events.until(started).await;
    host.called(2).await;
    let sink = host.sink();

    call.stop();
    host.open("first");
    sink.send(None, Update::Commentary("Te laat.".into()));
    assert_eq!(peer.command().await["type"], "session.close");
    assert!(
        timeout(Duration::from_millis(200), peer.next())
            .await
            .is_err(),
        "nothing follows session.close"
    );
    peer.send(json!({
        "type": "session.closed", "event_id": "c", "reason": "close_requested",
        "session": {}, "usage": { "seconds": 4 },
    }))
    .await;
    let seen = events.rest().await;
    assert_eq!(seen, [closed("close_requested", Some(4), true)]);
    host.open("second");
    sink.send(None, Update::Commentary("Veel te laat.".into()));
    sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn stop_is_idempotent_and_drop_stops_too() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    events
        .until(|e| matches!(e, CallEvent::Started { .. }))
        .await;
    call.stop();
    call.stop();
    drop(call);
    peer.finish(2).await;
    assert_eq!(
        events.rest().await,
        [closed("close_requested", Some(2), true)]
    );
    while let Some(event) = peer.next().await {
        assert_ne!(event["type"], "session.close", "only one close");
    }
}

#[tokio::test]
async fn dropping_the_call_closes_gracefully() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    drop(call);
    peer.finish(2).await;
    assert_eq!(
        events.rest().await.last(),
        Some(&closed("close_requested", Some(2), true))
    );
}

#[tokio::test]
async fn a_dropped_connection_ends_in_one_unconfirmed_closed() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    peer.send(json!({
        "type": "session.usage.updated", "event_id": "u", "usage": { "seconds": 12 },
    }))
    .await;
    events.until(|e| matches!(e, CallEvent::Usage { .. })).await;
    drop(peer);
    let seen = events.rest().await;
    assert!(matches!(&seen[..], [CallEvent::Error(_), _]), "{seen:?}");
    assert_eq!(seen[1], closed("connection_lost", Some(12), false));
    call.stop();
}

#[tokio::test]
async fn startup_failures_end_in_one_unconfirmed_closed() {
    // Rejected by an error event.
    let server = Server::new().await;
    let (_call, mut events) = call(&server.url, &Arc::default());
    let (mut peer, first) = server.accept().await;
    peer.send(json!({
        "type": "error", "event_id": "x",
        "error": {
            "type": "invalid_request_error", "code": "model_not_found",
            "message": "No such model.", "client_event_id": first["event_id"],
        },
    }))
    .await;
    let seen = events.rest().await;
    assert_eq!(seen[0], CallEvent::Connecting);
    assert!(matches!(&seen[1], CallEvent::Error(m) if m.contains("model_not_found")));
    assert_eq!(seen[2], closed("start_failed", None, false));

    // Rejected during the HTTP upgrade.
    let server = Server::new().await;
    let (_call, mut events) = call(&server.url, &Arc::default());
    let (mut stream, _) = server.listener.accept().await.unwrap();
    let body = format!(r#"{{"error":{{"code":"invalid_api_key","message":"{KEY}"}}}}"#);
    let response = format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    tokio::io::AsyncWriteExt::write_all(&mut stream, response.as_bytes())
        .await
        .unwrap();
    let seen = events.rest().await;
    assert!(matches!(&seen[0], CallEvent::Error(m) if m.contains("401")));
    assert_eq!(seen[1], closed("connect_failed", None, false));

    // Nobody there, and a target the key must not go to.
    let dead = Server::new().await.url;
    for url in [dead.as_str(), "ws://example.invalid/v1/live/sessions"] {
        let (_call, mut events) = call(url, &Arc::default());
        let seen = events.rest().await;
        assert!(matches!(&seen[..], [CallEvent::Error(_), _]));
        assert_eq!(seen[1], closed("connect_failed", None, false));
    }
}

#[tokio::test]
async fn stopping_while_the_session_starts_still_closes_it() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let (mut peer, _) = server.accept().await;
    call.stop();
    sleep(Duration::from_millis(100)).await;
    peer.send(started()).await;
    peer.finish(0).await;
    assert_eq!(
        events.rest().await,
        [
            CallEvent::Connecting,
            closed("close_requested", Some(0), true)
        ]
    );
}

#[tokio::test]
async fn a_missing_session_closed_times_out() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    events
        .until(|e| matches!(e, CallEvent::Started { .. }))
        .await;
    call.stop();
    assert_eq!(peer.command().await["type"], "session.close");
    let began = Instant::now();
    let event = timeout(Duration::from_secs(8), events.0.recv())
        .await
        .unwrap();
    assert_eq!(event, Some(closed("close_timeout", None, false)));
    assert!(began.elapsed() > Duration::from_secs(4));
}

#[tokio::test]
async fn interrupt_empties_the_queue() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    peer.speak(20).await;
    events.until(|e| *e == CallEvent::Speaking(true)).await;
    call.interrupt();
    let began = Instant::now();
    events.until(|e| *e == CallEvent::Speaking(false)).await;
    assert!(began.elapsed() < Duration::from_secs(1));
    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn words_spoken_during_playback_drop_the_queue() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    peer.speak(20).await;
    events.until(|e| *e == CallEvent::Speaking(true)).await;
    // The tail of what the user said before the assistant started: ignored.
    peer.user_says("...alsjeblieft.", 0).await;
    let quiet = timeout(
        Duration::from_millis(600),
        events.until(|e| *e == CallEvent::Speaking(false)),
    );
    assert!(quiet.await.is_err(), "still playing");
    peer.user_says("Wacht even", 500).await;
    events.until(|e| *e == CallEvent::Speaking(false)).await;
    call.stop();
    peer.finish(1).await;
    events.rest().await;
    let audio = call.audio_stats();
    assert_eq!(audio.transcript_barge_ins, 1);
    assert_eq!(audio.local_barge_ins, 0);
    assert_eq!(audio.underruns, 0);
    assert_eq!(audio.prebuffer_ms, 160);
}

#[tokio::test]
async fn live_call_reports_audio_gap_and_underrun_diagnostics() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let mut peer = server.start().await;
    let chunk_200ms = STANDARD.encode(1000i16.to_le_bytes().repeat(4_800));

    peer.send(json!({ "type": "session.output_audio.delta", "delta": chunk_200ms }))
        .await;
    events.until(|e| *e == CallEvent::Speaking(true)).await;
    // Wait long enough for the 200 ms chunk to drain and trigger a speech underrun.
    sleep(Duration::from_millis(320)).await;
    peer.send(json!({ "type": "session.output_audio.delta", "delta": chunk_200ms }))
        .await;
    sleep(Duration::from_millis(40)).await;

    call.stop();
    peer.finish(1).await;
    events.rest().await;
    let audio = call.audio_stats();
    assert!(
        audio.max_audio_gap_ms >= 250,
        "expected audio gap >= 250 ms, got {audio:?}"
    );
    assert!(audio.underruns >= 1, "expected underrun, got {audio:?}");
    assert!(
        audio.prebuffer_ms >= 220,
        "expected adaptive prebuffer >= 220 ms, got {audio:?}"
    );
}

#[tokio::test]
async fn initial_thinking_is_sent_once_after_started_and_capped_under_limit() {
    let server = Server::new().await;
    let long_briefing: String = (1..=30)
        .map(|i| {
            format!(
                "- [wacht op jou] T3 Voice / Thread {i} (waiting): Beantwoord de open vraag over caching."
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        t3voice_live::estimated_tokens(&long_briefing) > 500,
        "test input should exceed the 500-token server limit before truncation"
    );

    let (tx, rx) = unbounded_channel();
    let mut events = Events(rx);
    let mut cfg = config(&server.url);
    cfg.initial_thinking = Some(long_briefing);
    let call = LiveCall::start(&Handle::current(), cfg, Arc::<Host>::default(), tx);

    let (mut peer, first) = server.accept().await;
    assert_eq!(first["type"], "session.start");
    assert!(
        timeout(Duration::from_millis(150), peer.next())
            .await
            .is_err(),
        "initial briefing must not be sent before session.started"
    );

    peer.send(started()).await;
    let briefing = peer.command().await;
    assert_eq!(briefing["type"], "session.thinking.append");
    assert_eq!(briefing.get("delegation_id"), Some(&Value::Null));
    assert!(briefing["event_id"].is_string());
    let content = briefing["content"].as_str().unwrap();
    assert!(!content.is_empty());
    assert!(
        t3voice_live::estimated_tokens(content) <= t3voice_live::APPEND_TOKEN_BUDGET,
        "estimated tokens: {}",
        t3voice_live::estimated_tokens(content)
    );
    assert!(
        content.len() <= 500,
        "UTF-8 byte length {} exceeds BPE 500-token upper bound",
        content.len()
    );
    assert!(content.ends_with("caching."));
    peer.expect_quiet().await;

    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn initial_thinking_sends_silent_expiry_notice_when_ttl_elapses() {
    let server = Server::new().await;
    let (tx, rx) = unbounded_channel();
    let mut events = Events(rx);
    let mut cfg = config(&server.url);
    cfg.initial_thinking = Some("T3-overzicht (9 min geleden): 1 open.".into());
    cfg.initial_thinking_expires_at = Some(std::time::Instant::now() + Duration::from_millis(120));
    let call = LiveCall::start(&Handle::current(), cfg, Arc::<Host>::default(), tx);

    let mut peer = server.start().await;
    let initial = peer.command().await;
    assert_eq!(initial["type"], "session.thinking.append");
    assert_eq!(initial["content"], "T3-overzicht (9 min geleden): 1 open.");

    let expired = peer.command().await;
    assert_eq!(expired["type"], "session.thinking.append");
    assert_eq!(expired.get("delegation_id"), Some(&Value::Null));
    let notice = expired["content"].as_str().unwrap();
    assert!(
        notice.contains("stale")
            && notice.contains("T3 priorities")
            && notice.contains("settle-advice")
            && notice.len() <= 500,
        "{notice}"
    );
    peer.expect_quiet().await;

    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn initial_thinking_already_expired_during_handshake_is_skipped() {
    let server = Server::new().await;
    let (tx, rx) = unbounded_channel();
    let mut events = Events(rx);
    let mut cfg = config(&server.url);
    cfg.initial_thinking = Some("T3-overzicht (9 min geleden): 1 open.".into());
    cfg.initial_thinking_expires_at = Some(std::time::Instant::now() + Duration::from_millis(40));
    let call = LiveCall::start(&Handle::current(), cfg, Arc::<Host>::default(), tx);

    let (mut peer, first) = server.accept().await;
    assert_eq!(first["type"], "session.start");
    sleep(Duration::from_millis(80)).await;
    peer.send(started()).await;
    peer.expect_quiet().await;

    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn empty_initial_thinking_sends_nothing() {
    let server = Server::new().await;
    let (tx, rx) = unbounded_channel();
    let mut events = Events(rx);
    let mut cfg = config(&server.url);
    cfg.initial_thinking = Some("  \n\t ".into());
    let call = LiveCall::start(&Handle::current(), cfg, Arc::<Host>::default(), tx);

    let mut peer = server.start().await;
    peer.expect_quiet().await;

    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

#[tokio::test]
async fn mute_and_unmute_are_sent_once_per_change() {
    let server = Server::new().await;
    let (call, mut events) = call(&server.url, &Arc::default());
    let (mut peer, _) = server.accept().await;
    call.set_muted(true);
    sleep(Duration::from_millis(50)).await;
    peer.send(started()).await;
    assert_eq!(peer.command().await["type"], "session.input_audio.mute");
    call.set_muted(true);
    call.set_muted(false);
    assert_eq!(peer.command().await["type"], "session.input_audio.unmute");
    call.stop();
    peer.finish(1).await;
    events.rest().await;
}

fn idle_call(url: &str, host: &Arc<Host>, warn_ms: u64, close_ms: u64) -> (LiveCall, Events) {
    let (tx, rx) = unbounded_channel();
    let config = LiveConfig {
        idle: Some(IdlePolicy {
            warn_after: Duration::from_millis(warn_ms),
            close_after: Duration::from_millis(close_ms),
            notice: "Is er nog iemand?".into(),
        }),
        ..config(url)
    };
    let call = LiveCall::start(&Handle::current(), config, host.clone(), tx);
    (call, Events(rx))
}

fn warning(event: &CallEvent) -> bool {
    matches!(event, CallEvent::IdleWarning { .. })
}

#[tokio::test]
async fn an_unused_call_is_announced_to_end_and_then_closed() {
    let server = Server::new().await;
    let (_call, mut events) = idle_call(&server.url, &Arc::default(), 300, 500);
    let mut peer = server.start().await;
    let notice = peer.command().await;
    assert_eq!(notice["type"], "session.commentary.append");
    assert_eq!(notice["content"], "Is er nog iemand?");
    // Speaking the warning does not withdraw it, and is not cut off.
    let began = Instant::now();
    peer.speak(1).await;
    peer.finish(7).await;
    assert!(began.elapsed() > Duration::from_millis(900), "cut off");
    let seen = events.rest().await;
    assert!(!seen.contains(&CallEvent::IdleCancelled), "{seen:?}");
    let warned = seen.iter().position(warning).unwrap();
    let closing = seen.iter().position(|e| *e == CallEvent::IdleClosing);
    assert!(closing.unwrap() > warned);
    assert_eq!(seen.last(), Some(&closed("close_requested", Some(7), true)));
}

#[tokio::test]
async fn words_a_click_a_result_and_a_tool_call_keep_the_call_open() {
    let server = Server::new().await;
    let host = Host::gated(["slow"]);
    let (call, mut events) = idle_call(&server.url, &host, 300, 400);
    let mut peer = server.start().await;
    let cancelled = |e: &CallEvent| *e == CallEvent::IdleCancelled;

    events.until(warning).await;
    peer.user_says("Ja, ik ben er nog.", 100).await;
    events.until(cancelled).await;

    events.until(warning).await;
    call.interrupt();
    events.until(cancelled).await;

    // A call that runs longer than both periods together is not silence.
    events.until(warning).await;
    peer.created("resp_1").await;
    peer.function_call("call_1", "slow").await;
    events.until(cancelled).await;
    let quiet = timeout(Duration::from_millis(1000), events.until(warning)).await;
    assert!(quiet.is_err(), "warned while a tool was running");
    host.open("slow");

    events.until(warning).await;
    host.sink().send(None, Update::Commentary("Klaar.".into()));
    events.until(cancelled).await;

    events.until(|e| *e == CallEvent::IdleClosing).await;
}

/// Real microphone and speaker, still without any network. Run by hand:
/// `cargo test -p t3voice-live -- --ignored real_devices`
#[tokio::test]
#[ignore = "opens the real audio devices"]
async fn real_devices_stream_and_are_released() {
    let server = Server::new().await;
    let (tx, rx) = unbounded_channel();
    let mut events = Events(rx);
    let config = LiveConfig {
        audio: AudioMode::Device,
        ..config(&server.url)
    };
    let call = LiveCall::start(&Handle::current(), config, Arc::<Host>::default(), tx);
    let mut peer = server.start().await;
    let began = Instant::now();
    let mut loudest = 0;
    let mut bytes = 0;
    while began.elapsed() < Duration::from_secs(3) {
        let event = peer.next().await.unwrap();
        let audio = STANDARD.decode(event["audio"].as_str().unwrap()).unwrap();
        bytes += audio.len();
        for sample in audio.as_chunks().0 {
            loudest = loudest.max(i16::from_le_bytes(*sample).unsigned_abs());
        }
    }
    println!("{} ms of audio, loudest sample {loudest}", bytes / 48);
    assert!(loudest > 0, "only silence arrived");
    assert!((2_400..=3_300).contains(&(bytes / 48)));
    call.stop();
    peer.finish(3).await;
    let seen = events.rest().await;
    assert!(
        !seen.iter().any(|e| matches!(e, CallEvent::Error(_))),
        "{seen:?}"
    );
}
