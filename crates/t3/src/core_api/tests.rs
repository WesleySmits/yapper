//! Client tests against an in-process HTTP server on 127.0.0.1 with an
//! ephemeral port. Nothing here reaches a real Core or the Keychain.

use super::*;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use t3voice_core::secrets::{KEY_T3_CORE_CLIENT, KEY_T3_CREDENTIAL, SecretStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket};

const CREDENTIAL: &str = "t3c.c-0123456789abcdef.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

#[derive(Clone)]
enum Reply {
    Json { status: u16, body: String },
    Raw(String),
    Chunked { chunks: usize, chunk: usize },
    Stall,
}

struct FakeCore {
    port: u16,
    requests: Arc<AtomicUsize>,
    heads: Arc<Mutex<Vec<String>>>,
}

async fn fake_core(reply: Reply) -> FakeCore {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let heads = Arc::new(Mutex::new(Vec::new()));
    let (count, log) = (requests.clone(), heads.clone());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (count, log, reply) = (count.clone(), log.clone(), reply.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && head.len() < 16 * 1024 {
                    if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                count.fetch_add(1, Ordering::SeqCst);
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                match reply {
                    Reply::Json { status, body } => {
                        let response = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                    Reply::Raw(raw) => {
                        let _ = socket.write_all(raw.as_bytes()).await;
                    }
                    Reply::Chunked { chunks, chunk } => {
                        let _ = socket
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n")
                            .await;
                        let data = "x".repeat(chunk);
                        for _ in 0..chunks {
                            let piece = format!("{chunk:x}\r\n{data}\r\n");
                            if socket.write_all(piece.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                        let _ = socket.write_all(b"0\r\n\r\n").await;
                    }
                    Reply::Stall => {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    FakeCore {
        port,
        requests,
        heads,
    }
}

impl FakeCore {
    fn base(&self) -> CoreBaseUrl {
        CoreBaseUrl::parse(&format!("http://127.0.0.1:{}", self.port)).unwrap()
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

fn client(base: CoreBaseUrl) -> CoreClient {
    let mut config = CoreClientConfig::new(base);
    config.connect_timeout = Duration::from_millis(500);
    config.total_timeout = Duration::from_millis(400);
    config.max_body = 4 * 1024;
    CoreClient::new(config).unwrap()
}

fn credential() -> CoreCredential {
    CoreCredential::parse(CREDENTIAL).unwrap()
}

fn overview_body(revision: u64, environment: &str, threads: &[(&str, &str)]) -> String {
    let priorities: Vec<String> = threads
        .iter()
        .enumerate()
        .map(|(i, (id, code))| {
            format!(
                r#"{{"rank":{},"thread":{{"environmentId":"{environment}","threadId":"{id}"}},"projectKey":null,"reason":{{"code":"{code}","summary":"Private words never read."}}}}"#,
                i + 1
            )
        })
        .collect();
    format!(
        r#"{{"revision":{revision},"generatedAt":"2026-12-18T11:00:00Z","sources":[{{"environmentId":"{environment}","state":"online","lastReadAt":null,"coverage":"complete"}}],"projectSelection":{{"scope":"all","projectKeys":[]}},"priorities":[{}],"quota":{{"accounts":[]}}}}"#,
        priorities.join(",")
    )
}

async fn fetch(core: &FakeCore) -> Result<Overview, CoreError> {
    client(core.base())
        .overview(&credential(), &OverviewQuery::default())
        .await
}

#[tokio::test]
async fn sends_bearer_and_query_and_parses_the_overview() {
    let core = fake_core(Reply::Json {
        status: 200,
        body: overview_body(7, "mac", &[("t1", "blocked"), ("t2", "open")]),
    })
    .await;
    let overview = client(core.base())
        .overview(
            &credential(),
            &OverviewQuery {
                environment_id: Some("mac".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(overview.revision, 7);
    assert_eq!(overview.top(5), vec!["t1", "t2"]);
    let heads = core.heads.lock().unwrap();
    let head = heads[0].to_ascii_lowercase();
    assert!(
        head.starts_with("get /v1/overview?projects=all&environmentid=mac http/1.1\r\n"),
        "{head}"
    );
    assert!(head.contains(&format!(
        "authorization: bearer {}\r\n",
        CREDENTIAL.to_ascii_lowercase()
    )));
    assert!(head.contains(&format!("host: 127.0.0.1:{}\r\n", core.port)));
    assert_eq!(head.matches("\r\nhost: ").count(), 1, "{head}");
}

#[test]
fn the_host_header_always_names_the_port() {
    // Core's Host check is exact (`127.0.0.1:<port>`, `localhost:<port>`,
    // `[::1]:<port>`); the client would drop a default `:80` on its own.
    for (raw, host) in [
        ("http://127.0.0.1:80", "127.0.0.1:80"),
        ("http://127.0.0.1:80/", "127.0.0.1:80"),
        ("http://localhost:80", "localhost:80"),
        ("http://LOCALHOST:80", "localhost:80"),
        ("http://[::1]:80", "[::1]:80"),
        ("http://[0:0:0:0:0:0:0:1]:80", "[::1]:80"),
        ("http://127.0.0.1:4317", "127.0.0.1:4317"),
        ("http://[::1]:4317", "[::1]:4317"),
    ] {
        let base = CoreBaseUrl::parse(raw).unwrap();
        assert_eq!(base.authority(), host, "{raw}");
        let request = client(base)
            .overview_request(&credential(), &OverviewQuery::default())
            .unwrap();
        let sent: Vec<_> = request
            .headers()
            .get_all(reqwest::header::HOST)
            .iter()
            .collect();
        assert_eq!(sent, [host], "{raw}");
    }
}

#[tokio::test]
async fn localhost_sends_its_own_host_with_the_port() {
    let core = fake_core(Reply::Json {
        status: 200,
        body: overview_body(1, "mac", &[]),
    })
    .await;
    let base = CoreBaseUrl::parse(&format!("http://localhost:{}", core.port)).unwrap();
    client(base)
        .overview(&credential(), &OverviewQuery::default())
        .await
        .unwrap();
    let heads = core.heads.lock().unwrap();
    let head = heads[0].to_ascii_lowercase();
    assert!(
        head.contains(&format!("\r\nhost: localhost:{}\r\n", core.port)),
        "{head}"
    );
    assert_eq!(head.matches("\r\nhost: ").count(), 1, "{head}");
}

#[tokio::test]
async fn localhost_is_pinned_to_loopback() {
    // The base URL itself pins `localhost` to 127.0.0.1 on its port, so name
    // resolution is never asked; an IP host needs no pin.
    let localhost = CoreBaseUrl::parse("http://localhost:4317").unwrap();
    assert_eq!(
        localhost.pinned(),
        Some(std::net::SocketAddr::from(([127, 0, 0, 1], 4317)))
    );
    for ip in ["http://127.0.0.1:4317", "http://[::1]:4317"] {
        assert_eq!(CoreBaseUrl::parse(ip).unwrap().pinned(), None, "{ip}");
    }
    // And the client connects through that pin.
    let core = fake_core(Reply::Json {
        status: 200,
        body: overview_body(1, "mac", &[]),
    })
    .await;
    let base = CoreBaseUrl::parse(&format!("http://localhost:{}", core.port)).unwrap();
    assert_eq!(
        base.pinned(),
        Some(std::net::SocketAddr::from(([127, 0, 0, 1], core.port)))
    );
    let overview = client(base)
        .overview(&credential(), &OverviewQuery::default())
        .await
        .unwrap();
    assert_eq!(overview.revision, 1);
    assert_eq!(core.requests(), 1);
}

#[tokio::test]
async fn unauthenticated_forbidden_and_other_statuses() {
    let unauthenticated = fake_core(Reply::Json {
        status: 401,
        body: r#"{"error":{"code":"unauthenticated","message":"No credential."}}"#.into(),
    })
    .await;
    assert_eq!(
        fetch(&unauthenticated).await,
        Err(CoreError::Unauthenticated)
    );

    let forbidden = fake_core(Reply::Json {
        status: 403,
        body: r#"{"error":{"code":"forbidden","message":"Missing scope."}}"#.into(),
    })
    .await;
    assert_eq!(
        fetch(&forbidden).await,
        Err(CoreError::Forbidden {
            code: Some("forbidden".into())
        })
    );

    let shutting_down = fake_core(Reply::Json {
        status: 503,
        body: "not json".into(),
    })
    .await;
    assert_eq!(
        fetch(&shutting_down).await,
        Err(CoreError::Status {
            status: 503,
            code: None
        })
    );
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let core = fake_core(Reply::Raw(
        "HTTP/1.1 302 Found\r\nlocation: http://example.com/v1/overview\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into(),
    ))
    .await;
    assert_eq!(
        fetch(&core).await,
        Err(CoreError::Status {
            status: 302,
            code: None
        })
    );
    assert_eq!(core.requests(), 1);
}

#[tokio::test]
async fn malformed_json_is_refused() {
    let core = fake_core(Reply::Json {
        status: 200,
        body: r#"{"revision": "seven"}"#.into(),
    })
    .await;
    assert_eq!(fetch(&core).await, Err(CoreError::Malformed));
}

#[tokio::test]
async fn oversized_body_is_refused_by_length_and_while_streaming() {
    let declared = fake_core(Reply::Json {
        status: 200,
        body: "x".repeat(8 * 1024),
    })
    .await;
    assert_eq!(fetch(&declared).await, Err(CoreError::TooLarge));

    let streamed = fake_core(Reply::Chunked {
        chunks: 64,
        chunk: 1024,
    })
    .await;
    assert_eq!(fetch(&streamed).await, Err(CoreError::TooLarge));
}

#[tokio::test]
async fn a_core_that_does_not_answer_times_out() {
    let core = fake_core(Reply::Stall).await;
    let started = std::time::Instant::now();
    assert_eq!(fetch(&core).await, Err(CoreError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(3));
}

/// A loopback port that is ours but has no listener: it belongs to the
/// local end of an open connection, so a new connection to it is refused at
/// once (a bound socket that never connects is silently dropped on macOS).
/// The port cannot be reused while the returned sockets live.
struct HeldPort {
    _sockets: (
        TcpListener,
        tokio::net::TcpStream,
        (tokio::net::TcpStream, std::net::SocketAddr),
    ),
}

async fn refusing_port() -> (HeldPort, u16) {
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
    let held = HeldPort {
        _sockets: (listener, local.unwrap(), accepted.unwrap()),
    };
    (held, port)
}

#[tokio::test]
async fn core_down_is_connection_refused() {
    let (_held, port) = refusing_port().await;
    let base = CoreBaseUrl::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    assert_eq!(
        client(base)
            .overview(&credential(), &OverviewQuery::default())
            .await,
        Err(CoreError::ConnectionRefused)
    );
}

#[tokio::test]
async fn an_environment_id_outside_cores_shape_is_never_sent() {
    let core = fake_core(Reply::Json {
        status: 200,
        body: overview_body(1, "mac", &[]),
    })
    .await;
    let result = client(core.base())
        .overview(
            &credential(),
            &OverviewQuery {
                environment_id: Some("mac&projects=focus".into()),
            },
        )
        .await;
    assert_eq!(result, Err(CoreError::InvalidQuery));
    assert_eq!(core.requests(), 0);
}

#[test]
fn only_loopback_http_base_urls_are_accepted() {
    for ok in [
        "http://127.0.0.1:4317",
        "http://127.0.0.1:4317/",
        "http://[::1]:4317",
        "http://localhost:4317",
        // The scheme's default port, written out, is a port like any other.
        "http://127.0.0.1:80",
        "http://127.0.0.1:80/",
        "http://[::1]:80",
        "http://localhost:80",
    ] {
        assert!(CoreBaseUrl::parse(ok).is_ok(), "{ok}");
    }
    assert_eq!(
        CoreBaseUrl::parse("http://localhost:80").unwrap().pinned(),
        Some(std::net::SocketAddr::from(([127, 0, 0, 1], 80)))
    );
    let refused = [
        ("http://192.168.1.10:4317", BaseUrlError::NotLoopback),
        ("http://example.com:4317", BaseUrlError::NotLoopback),
        ("http://127.0.0.2:4317", BaseUrlError::NotLoopback),
        ("http://0.0.0.0:4317", BaseUrlError::NotLoopback),
        (
            "http://localhost.example.com:4317",
            BaseUrlError::NotLoopback,
        ),
        ("https://127.0.0.1:4317", BaseUrlError::NotHttp),
        ("ws://127.0.0.1:4317", BaseUrlError::NotHttp),
        ("http://127.0.0.1", BaseUrlError::MissingPort),
        ("http://127.0.0.1/", BaseUrlError::MissingPort),
        ("http://127.0.0.1:", BaseUrlError::MissingPort),
        ("http://[::1]", BaseUrlError::MissingPort),
        ("http://localhost", BaseUrlError::MissingPort),
        ("http://127.0.0.1:0", BaseUrlError::MissingPort),
        ("http://localhost:0", BaseUrlError::MissingPort),
        ("http://[::1]:0", BaseUrlError::MissingPort),
        ("http://user:pw@127.0.0.1:4317", BaseUrlError::Extra),
        ("http://127.0.0.1:4317/api", BaseUrlError::Extra),
        ("http://127.0.0.1:4317/?x=1", BaseUrlError::Extra),
        ("not a url", BaseUrlError::Invalid),
    ];
    for (raw, error) in refused {
        assert_eq!(CoreBaseUrl::parse(raw), Err(error), "{raw}");
    }
}

#[test]
fn credential_shape_and_redacted_debug() {
    assert!(CoreCredential::parse(CREDENTIAL).is_some());
    let secret = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    assert!(CoreCredential::parse(&format!("  t3c.c-ffffffffffffffff.{secret}\n")).is_some());
    for bad in [
        String::new(),
        "t3c.x.x".into(),
        "t3c..x".into(),
        "abc.def.ghi".into(),
        format!("t3c.voice-test.{secret}"),
        format!("t3c.c-0123456789ABCDEF.{secret}"),
        format!("t3c.c-0123456789abcde.{secret}"),
        format!("t3c.c-0123456789abcdef0.{secret}"),
        format!("t3c.d-0123456789abcdef.{secret}"),
        format!("t3c.c-0123456789abcdeg.{secret}"),
        format!("t3c.c-0123456789abcdef.{}", &secret[1..]),
        format!("t3c.c-0123456789abcdef.{secret}A"),
        format!("t3c.c-0123456789abcdef.{}+", &secret[1..]),
        format!("t3c.c-0123456789abcdef.{}=", &secret[1..]),
        format!("t3c.c-0123456789abcdef.{} A", &secret[2..]),
        format!("t3c.c-0123456789abcdef.{secret}.extra"),
        format!("T3C.c-0123456789abcdef.{secret}"),
    ] {
        assert!(CoreCredential::parse(&bad).is_none(), "{bad}");
    }
    let debug = format!("{:?}", credential());
    assert!(!debug.contains("AAAA"), "{debug}");
}

/// Records which items are read; holds the T3 Code credential too, which the
/// Core source must never touch.
#[derive(Default)]
struct RecordingStore {
    items: Mutex<HashMap<String, String>>,
    reads: Mutex<Vec<String>>,
}

impl SecretStore for RecordingStore {
    fn get(&self, key: &str) -> t3voice_core::Result<Option<String>> {
        self.reads.lock().unwrap().push(key.into());
        Ok(self.items.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> t3voice_core::Result<()> {
        self.items.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> t3voice_core::Result<()> {
        self.items.lock().unwrap().remove(key);
        Ok(())
    }
}

#[test]
fn stored_credential_reads_only_its_own_item() {
    let store = Arc::new(RecordingStore::default());
    store.set(KEY_T3_CREDENTIAL, CREDENTIAL).unwrap();
    let source = StoredCoreCredential::new(store.clone());
    assert_eq!(source.credential(), CredentialLookup::NotConfigured);
    store.set(KEY_T3_CORE_CLIENT, "not-a-credential").unwrap();
    assert_eq!(source.credential(), CredentialLookup::NotConfigured);
    store.set(KEY_T3_CORE_CLIENT, CREDENTIAL).unwrap();
    assert_eq!(source.credential(), CredentialLookup::Found(credential()));
    assert!(
        store
            .reads
            .lock()
            .unwrap()
            .iter()
            .all(|key| key == KEY_T3_CORE_CLIENT)
    );
    assert_ne!(KEY_T3_CORE_CLIENT, KEY_T3_CREDENTIAL);
}

#[tokio::test]
async fn shadow_without_credential_sends_nothing() {
    let core = fake_core(Reply::Json {
        status: 200,
        body: overview_body(1, "mac", &[]),
    })
    .await;
    let shadow = CoreShadow::new(
        client(core.base()),
        Arc::new(StoredCoreCredential::new(Arc::new(
            RecordingStore::default(),
        ))),
        OverviewQuery::default(),
    );
    let outcome = shadow.run(&VoiceRanking::default(), RevisionPin::Any).await;
    assert_eq!(
        outcome,
        ShadowOutcome::NotComparable(NotComparable::CredentialNotConfigured)
    );
    assert_eq!(core.requests(), 0);
}

#[tokio::test]
async fn shadow_end_to_end_reports_equal_and_differing() {
    let threads = [("t1", "blocked"), ("t2", "open")];
    let core = fake_core(Reply::Json {
        status: 200,
        body: overview_body(3, "mac", &threads),
    })
    .await;
    let store = Arc::new(RecordingStore::default());
    store.set(KEY_T3_CORE_CLIENT, CREDENTIAL).unwrap();
    let shadow = CoreShadow::new(
        client(core.base()),
        Arc::new(StoredCoreCredential::new(store)),
        OverviewQuery {
            environment_id: Some("mac".into()),
        },
    );
    let voice = |entries: &[(&str, &str)]| VoiceRanking {
        entries: entries
            .iter()
            .map(|(id, code)| VoiceEntry {
                thread_id: (*id).into(),
                category: (*code).into(),
            })
            .collect(),
        fresh: true,
    };
    assert_eq!(
        shadow.run(&voice(&threads), RevisionPin::Any).await,
        ShadowOutcome::Equal {
            revision: 3,
            compared: 2
        }
    );
    let outcome = shadow
        .run(
            &voice(&[("t2", "open"), ("t1", "blocked")]),
            RevisionPin::Any,
        )
        .await;
    assert!(matches!(
        outcome,
        ShadowOutcome::Differing { ref differences, .. } if differences.order && differences.top_five.is_some()
    ));
    assert!(
        !outcome.log_line().contains("t1"),
        "the log line carries counts only"
    );
    assert_eq!(
        shadow
            .run(&voice(&threads), RevisionPin::ChangedFrom(3))
            .await,
        ShadowOutcome::NotComparable(NotComparable::RevisionUnchanged { revision: 3 })
    );
    assert_eq!(core.requests(), 3);
}

#[test]
fn voice_ranking_uses_voice_order_and_core_codes() {
    use crate::index::IndexedThread;
    let thread = |id: &str, status: &str, waiting: bool| IndexedThread {
        pinned: None,
        thread_id: id.into(),
        project_id: None,
        project_name: None,
        title: "Private title".into(),
        status: status.into(),
        updated_at: "2026-12-18T10:00:00Z".into(),
        last_read_updated_at: None,
        waiting_for_input: waiting,
        pending_question: None,
        latest_run_status: None,
        pull_requests: Vec::new(),
        last_message_snippet: None,
        card: None,
    };
    let index = ThreadIndex {
        threads: vec![
            thread("b-open", "running", false),
            thread("a-failed", "failed", false),
            thread("c-waiting", "running", true),
        ],
        ..ThreadIndex::default()
    };
    let ranking = voice_ranking(&index, &[], true);
    let pairs: Vec<(&str, &str)> = ranking
        .entries
        .iter()
        .map(|e| (e.thread_id.as_str(), e.category.as_str()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("c-waiting", "urgent-or-waiting-for-input"),
            ("a-failed", "blocked"),
            ("b-open", "open"),
        ]
    );
}

#[tokio::test]
async fn digest_request_sends_accept_language_without_mutating_v1_body() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = CoreBaseUrl::parse(&format!("http://127.0.0.1:{}", addr.port())).unwrap();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).await.unwrap();
        let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        let response_body = serde_json::json!({
            "sources": [{
                "environmentId": "mac",
                "state": "online",
                "coverage": "complete"
            }],
            "content": {
                "stored": true,
                "summaries": true
            },
            "digests": [
                {
                    "thread": { "environmentId": "mac", "threadId": "t-match" },
                    "updatedAt": "2026-12-20T10:00:00Z",
                    "cardPending": false,
                    "card": {
                        "goal": "認証を修正する",
                        "currentState": "回答待ち",
                        "expectedAction": "方式を選ぶ",
                        "waitingForAnswer": true,
                        "readyForReviewOrSettle": false,
                        "urgency": "high",
                        "reason": "期限が近い",
                        "summarizedUpdatedAt": "2026-12-20T10:00:00Z",
                        "locale": "ja"
                    }
                },
                {
                    "thread": { "environmentId": "mac", "threadId": "t-mismatch" },
                    "updatedAt": "2026-12-20T10:00:00Z",
                    "cardPending": false,
                    "card": {
                        "goal": "Nederlands doel",
                        "currentState": "Nederlandse staat",
                        "expectedAction": null,
                        "waitingForAnswer": false,
                        "readyForReviewOrSettle": false,
                        "urgency": "low",
                        "reason": "Nederlandse reden",
                        "summarizedUpdatedAt": "2026-12-20T10:00:00Z",
                        "locale": "nl"
                    }
                }
            ]
        })
        .to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
            response_body.len()
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
        (head.to_owned(), body.to_owned())
    });

    let c = client(base);
    let make_thread = |id: &str| crate::index::IndexedThread {
        pinned: None,
        thread_id: id.into(),
        project_id: None,
        project_name: None,
        title: "Title".into(),
        status: "running".into(),
        updated_at: "2026-12-20T10:00:00Z".into(),
        last_read_updated_at: Some("2026-12-20T10:00:00Z".into()),
        waiting_for_input: false,
        pending_question: None,
        latest_run_status: None,
        pull_requests: Vec::new(),
        last_message_snippet: None,
        card: None,
    };
    let threads = [make_thread("t-match"), make_thread("t-mismatch")];
    let result = c
        .summary_cards(
            &credential(),
            "mac",
            &threads,
            "ctx-ja",
            t3voice_core::Locale::Ja,
        )
        .await
        .unwrap();

    let (head, body) = server.await.unwrap();
    let lower_head = head.to_ascii_lowercase();
    assert!(
        lower_head.contains("accept-language: ja"),
        "expected Accept-Language: ja header:\n{head}"
    );
    let parsed_body: serde_json::Value = serde_json::from_str(&body).unwrap();
    let obj = parsed_body.as_object().unwrap();
    assert_eq!(
        obj.keys().collect::<Vec<_>>(),
        vec!["threads"],
        "v1 request schema forbids extra properties: {body}"
    );
    assert_eq!(result.cards.len(), 1);
    let matched = result.cards.get("t-match").expect("matching ja card");
    assert_eq!(matched.language.as_deref(), Some("ja"));
    assert!(!result.cards.contains_key("t-mismatch"));
    assert_eq!(result.language_mismatches, 1);
    assert_eq!(result.unspecified_language, 0);
}
