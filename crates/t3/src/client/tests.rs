//! The client against a mock T3 Code server on localhost: MCP endpoint and
//! authorization server in one, like the real thing.

use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::sync::Mutex as StdMutex;
use t3voice_core::secrets::MemoryStore;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use url::Url;

const TOKEN: &str = "mock-token-1";

#[derive(Default)]
struct Mock {
    base: String,
    /// Answer JSON-RPC requests as an event stream.
    sse: bool,
    /// Tokens the MCP endpoint accepts.
    tokens: Vec<String>,
    session: u32,
    initialized: bool,
    /// Every `tools/call`: name and arguments.
    calls: Vec<(String, Value)>,
    /// Results per tool, used up front to back; the last one repeats.
    results: HashMap<String, Vec<Value>>,
    issue_refresh_token: bool,
    challenge: Option<String>,
    revoked: Vec<String>,
}

type Shared = Arc<StdMutex<Mock>>;

struct Request {
    method: String,
    url: Url,
    headers: HashMap<String, String>,
    body: String,
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        headers: vec![("content-type", "application/json".into())],
        body: body.to_string(),
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&bytes);
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let mut lines = head.lines();
        let mut first = lines.next()?.split(' ');
        let headers: HashMap<_, _> = lines
            .filter_map(|l| l.split_once(": "))
            .map(|(k, v)| (k.to_lowercase(), v.to_owned()))
            .collect();
        let length = headers
            .get("content-length")
            .map_or(0, |l| l.parse().unwrap());
        if body.len() >= length {
            return Some(Request {
                method: first.next()?.into(),
                url: Url::parse(&format!("http://mock{}", first.next()?)).ok()?,
                headers,
                body: body.into(),
            });
        }
    }
}

async fn serve(mock: Mock) -> Shared {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let shared = Arc::new(StdMutex::new(Mock { base, ..mock }));
    let state = shared.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let state = state.clone();
            tokio::spawn(async move {
                let Some(request) = read_request(&mut stream).await else {
                    return;
                };
                let reply = route(&mut state.lock().unwrap(), &request);
                let mut head = format!(
                    "HTTP/1.1 {} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                    reply.status,
                    reply.body.len()
                );
                for (name, value) in reply.headers {
                    head += &format!("{name}: {value}\r\n");
                }
                let _ = stream
                    .write_all(format!("{head}\r\n{}", reply.body).as_bytes())
                    .await;
            });
        }
    });
    shared
}

fn form(text: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(text.as_bytes())
        .into_owned()
        .collect()
}

fn route(mock: &mut Mock, request: &Request) -> Reply {
    let base = mock.base.clone();
    match (request.method.as_str(), request.url.path()) {
        ("POST", "/mcp") => mcp(mock, request),
        ("GET", "/.well-known/oauth-protected-resource/mcp") => reply(
            200,
            json!({"resource": format!("{base}/mcp"), "authorization_servers": [base],
                   "scopes_supported": ["orchestration:read", "orchestration:operate"]}),
        ),
        ("GET", "/.well-known/oauth-authorization-server") => reply(
            200,
            json!({"issuer": base, "authorization_endpoint": format!("{base}/a"),
                   "token_endpoint": format!("{base}/t"), "registration_endpoint": format!("{base}/r"),
                   "revocation_endpoint": format!("{base}/x"),
                   "code_challenge_methods_supported": ["S256"],
                   "authorization_response_iss_parameter_supported": true}),
        ),
        ("POST", "/r") => {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            assert_eq!(body["client_name"], "Yapper");
            assert_eq!(body["token_endpoint_auth_method"], "none");
            reply(201, json!({"client_id": "client-1"}))
        }
        ("POST", "/t") => {
            let form = form(&request.body);
            let valid = match form["grant_type"].as_str() {
                "authorization_code" => {
                    let hash = Sha256::digest(form["code_verifier"].as_bytes());
                    form["code"] == "code-1"
                        && form["client_id"] == "client-1"
                        && form["resource"] == format!("{base}/mcp")
                        && mock.challenge == Some(URL_SAFE_NO_PAD.encode(hash))
                }
                _ => form["refresh_token"] == "refresh-1",
            };
            if !valid {
                return reply(400, json!({"error": "invalid_grant"}));
            }
            let token = format!("mock-token-{}", mock.tokens.len() + 1);
            mock.tokens = vec![String::new(); mock.tokens.len()];
            mock.tokens.push(token.clone());
            let mut body = json!({"access_token": token, "token_type": "Bearer",
                                  "expires_in": 3600, "scope": "orchestration:read"});
            if mock.issue_refresh_token {
                body["refresh_token"] = json!("refresh-1");
            }
            reply(200, body)
        }
        ("POST", "/x") => {
            let token = form(&request.body)["token"].clone();
            mock.revoked.push(token);
            reply(200, json!({}))
        }
        _ => reply(404, json!({})),
    }
}

fn mcp(mock: &mut Mock, request: &Request) -> Reply {
    let authorized = request
        .headers
        .get("authorization")
        .and_then(|h| h.strip_prefix("Bearer "))
        .is_some_and(|token| mock.tokens.iter().any(|t| t == token));
    if !authorized {
        let mut unauthorized = reply(401, json!({"error": "invalid_mcp_credential"}));
        let url = format!("{}/.well-known/oauth-protected-resource/mcp", mock.base);
        unauthorized.headers.push((
            "www-authenticate",
            format!("Bearer resource_metadata=\"{url}\""),
        ));
        return unauthorized;
    }
    assert_eq!(
        request.headers["accept"],
        "application/json, text/event-stream"
    );
    let body: Value = serde_json::from_str(&request.body).unwrap();
    let method = body["method"].as_str().unwrap();
    let mut session_header = Vec::new();
    if method == "initialize" {
        mock.session += 1;
        mock.initialized = false;
        session_header.push(("mcp-session-id", format!("s{}", mock.session)));
    } else {
        if request.headers.get("mcp-session-id") != Some(&format!("s{}", mock.session)) {
            return reply(404, json!({}));
        }
        assert_eq!(request.headers["mcp-protocol-version"], "2025-06-18");
    }
    let result = match method {
        "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {},
                               "serverInfo": {"name": "Mock T3", "version": "9"}}),
        "notifications/initialized" => {
            mock.initialized = true;
            return reply(202, json!(null));
        }
        _ if !mock.initialized => panic!("{method} before notifications/initialized"),
        "tools/list" if body["params"]["cursor"] == "two" => json!({"tools": [{"name": "b"}]}),
        "tools/list" => json!({"tools": [{"name": "a"}], "nextCursor": "two"}),
        "tools/call" => {
            let name = body["params"]["name"].as_str().unwrap().to_owned();
            mock.calls
                .push((name.clone(), body["params"]["arguments"].clone()));
            let results = mock.results.get_mut(&name).expect("unexpected tool");
            if results.len() > 1 {
                results.remove(0)
            } else {
                results[0].clone()
            }
        }
        other => panic!("unexpected method {other}"),
    };
    let message = json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
    let mut answer = if mock.sse {
        let note = json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {}});
        Reply {
            status: 200,
            headers: vec![("content-type", "text/event-stream".into())],
            body: format!("event: message\ndata: {note}\n\nevent: message\ndata: {message}\n\n"),
        }
    } else {
        reply(200, message)
    };
    answer.headers.extend(session_header);
    answer
}

fn structured(value: Value) -> Value {
    json!({"content": [], "structuredContent": value})
}

fn as_text(value: Value) -> Value {
    json!({"content": [{"type": "text", "text": value.to_string()}]})
}

fn credential(endpoint: &str, token: &str) -> Value {
    json!({"endpoint": endpoint, "access_token": token, "token_type": "Bearer",
           "client_id": "client-1", "scope": null, "expires_at": null, "refresh_token": null})
}

/// A client for the mock; with `stored`, a credential for it in the store.
fn client(mock: &Shared, stored: Option<Value>) -> (Arc<T3Client>, Arc<MemoryStore>) {
    let secrets = Arc::new(MemoryStore::default());
    let endpoint = format!("{}/mcp", mock.lock().unwrap().base);
    if let Some(mut value) = stored {
        value["endpoint"] = json!(endpoint);
        secrets.set(KEY_T3_CREDENTIAL, &value.to_string()).unwrap();
    }
    let config = T3Config {
        endpoint,
        ..T3Config::default()
    };
    (Arc::new(T3Client::new(config, secrets.clone())), secrets)
}

async fn connected(mock: Mock) -> (Shared, Arc<T3Client>) {
    let shared = serve(Mock {
        tokens: vec![TOKEN.into()],
        ..mock
    })
    .await;
    let (client, _) = client(&shared, Some(credential("", TOKEN)));
    (shared, client)
}

fn results<const N: usize>(tools: [(&str, Vec<Value>); N]) -> HashMap<String, Vec<Value>> {
    tools
        .into_iter()
        .map(|(name, r)| (name.to_owned(), r))
        .collect()
}

#[tokio::test]
async fn connect_reports_the_server_over_json_and_sse() {
    for sse in [false, true] {
        let (_, client) = connected(Mock {
            sse,
            ..Mock::default()
        })
        .await;
        for _ in 0..2 {
            let info = client.connect().await.unwrap();
            assert_eq!(info.server_name, "Mock T3");
            assert_eq!(info.server_version, "9");
            assert_eq!(info.protocol_version, "2025-06-18");
            assert_eq!(info.tool_names, ["a", "b"]);
        }
    }
}

#[tokio::test]
async fn projects_are_paged_and_archived_ones_skipped() {
    let project = |id: &str, archived: Value| {
        json!({"id": id, "title": format!("P {id}"), "workspaceRoot": format!("/{id}"),
               "archivedAt": archived, "deletedAt": null})
    };
    let (mock, client) = connected(Mock {
        results: results([(
            "t3_project_list",
            vec![
                structured(json!({"projects": [project("1", json!(null)), project("2", json!("2026"))], "nextCursor": 2})),
                as_text(json!({"projects": [project("1", json!(null)), project("3", json!(null))], "nextCursor": null})),
            ],
        )]),
        ..Mock::default()
    })
    .await;
    let projects = client.list_projects().await.unwrap();
    assert_eq!(
        projects.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        ["1", "3"]
    );
    assert_eq!(projects[0].name, "P 1");
    assert_eq!(projects[0].path.as_deref(), Some("/1"));
    assert_eq!(mock.lock().unwrap().calls[1].1["cursor"], 2);
}

#[tokio::test]
async fn threads_respect_scope_and_limit() {
    let thread =
        |id: &str| json!({"threadId": id, "projectId": "p", "title": id, "status": "running"});
    let page = structured(json!({"threads": [thread("a"), thread("b")], "nextCursor": 2}));
    let (mock, client) = connected(Mock {
        results: results([("t3_thread_list", vec![page])]),
        ..Mock::default()
    })
    .await;
    let threads = client.list_threads(None, 1).await.unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].state.as_deref(), Some("running"));
    client.list_threads(Some("p"), 2).await.unwrap();
    let calls = &mock.lock().unwrap().calls;
    assert_eq!(
        calls[0].1,
        json!({"allProjects": true, "includeSubagents": false, "limit": 1})
    );
    assert_eq!(
        calls[1].1,
        json!({"projectId": "p", "includeSubagents": false, "limit": 2})
    );
}

fn thread_page(status: &str, pending: u64, items: Value, earlier: Value) -> Value {
    structured(json!({
        "thread": {"threadId": "t", "projectId": "p", "title": "T", "status": status,
                   "pendingRequestCount": pending},
        "recentRuns": [], "items": items, "nextPosition": 9, "hasMore": false,
        "earlierPosition": earlier,
    }))
}

#[tokio::test]
async fn reading_finds_the_newest_answer_across_pages() {
    let (mock, client) = connected(Mock {
        results: results([(
            "t3_thread_read",
            vec![
                thread_page(
                    "completed",
                    0,
                    json!([{"position": 8, "type": "user_message", "text": "vraag"}]),
                    json!(8),
                ),
                thread_page(
                    "completed",
                    0,
                    json!([
                        {"position": 3, "type": "assistant_message", "text": "oud"},
                        {"position": 5, "type": "assistant_message", "text": "nieuw"},
                        {"position": 6, "type": "assistant_message", "text": " "},
                    ]),
                    json!(null),
                ),
            ],
        )]),
        ..Mock::default()
    })
    .await;
    let digest = client.read_thread("t").await.unwrap();
    assert_eq!(digest.latest_assistant_text.as_deref(), Some("nieuw"));
    assert!(!digest.working && digest.pending_question.is_none());
    assert_eq!(mock.lock().unwrap().calls[1].1["beforePosition"], 8);
}

#[tokio::test]
async fn reading_reports_the_open_question() {
    let questions =
        json!([{"question": "Welke kleur?", "options": [{"label": "Rood"}, {"label": "Blauw"}]}]);
    let (mock, client) = connected(Mock {
        results: results([(
            "t3_thread_read",
            vec![
                thread_page("running", 1, json!([{"position": 1, "type": "assistant_message", "text": "Hoi"}]), json!(null)),
                thread_page("running", 1, json!([
                    {"position": 2, "type": "user_input_request", "status": "completed", "text": "[{\"question\":\"Oud?\"}]"},
                    {"position": 4, "type": "user_input_request", "status": "running", "text": questions.to_string()},
                ]), json!(null)),
            ],
        )]),
        ..Mock::default()
    })
    .await;
    let digest = client.read_thread("t").await.unwrap();
    assert_eq!(
        digest.pending_question.as_deref(),
        Some("Welke kleur? Options: Rood, Blauw.")
    );
    assert!(!digest.working);
    assert_eq!(mock.lock().unwrap().calls[1].1["view"], "activity");
}

#[tokio::test]
async fn launching_and_sending_use_the_real_argument_names() {
    let launched =
        structured(json!({"threadId": "t9", "projectId": "p", "runId": "r", "status": "queued"}));
    let sent = structured(
        json!({"threadId": "t9", "messageId": "m", "runId": "r", "status": "running", "delivery": "steered"}),
    );
    let (mock, client) = connected(Mock {
        results: results([
            ("t3_thread_launch", vec![launched]),
            ("t3_thread_send", vec![sent]),
        ]),
        ..Mock::default()
    })
    .await;
    let thread = client.start_thread("p", "Maak een knop").await.unwrap();
    assert_eq!(
        (thread.id.as_str(), thread.title.as_str()),
        ("t9", "Maak een knop")
    );
    client.send_to_thread("t9", "Groter").await.unwrap();
    let calls = &mock.lock().unwrap().calls;
    assert_eq!(calls[0].1["projectId"], "p");
    assert_eq!(calls[0].1["message"], "Maak een knop");
    assert_eq!(calls[1].1["message"], "Groter");
    assert!(calls.iter().all(|(_, a)| a["clientRequestId"].is_string()));
}

#[tokio::test]
async fn tool_errors_become_protocol_errors_without_the_token() {
    let text = json!({"code": "invalid_request", "message": format!("Nope {TOKEN}")}).to_string();
    let error = json!({"isError": true, "content": [{"type": "text", "text": text}]});
    let (_, client) = connected(Mock {
        results: results([("t3_thread_send", vec![error])]),
        ..Mock::default()
    })
    .await;
    match client.send_to_thread("t", "x").await {
        Err(Error::Protocol(message)) => assert_eq!(message, "Nope [verborgen]"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn raw_calls_return_the_result_text_without_the_token() {
    let both = json!({"content": [{"type": "text", "text": "los"}], "structuredContent": {"a": [1, TOKEN]}});
    let parts = json!({"content": [{"type": "text", "text": "een"}, {"type": "image", "data": "x"},
                                   {"type": "text", "text": "twee"}]});
    let (_, client) = connected(Mock {
        results: results([("a", vec![both, parts])]),
        ..Mock::default()
    })
    .await;
    let call = || ToolServer::call(client.as_ref(), "a", json!({}), READ_TIMEOUT);
    assert_eq!(call().await.unwrap(), r#"{"a":[1,"[verborgen]"]}"#);
    assert_eq!(call().await.unwrap(), "een\ntwee");
    assert_eq!(client.catalogue().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_lost_session_is_renewed_once() {
    let page = structured(json!({"projects": [], "nextCursor": null}));
    let (mock, client) = connected(Mock {
        results: results([("t3_project_list", vec![page])]),
        ..Mock::default()
    })
    .await;
    client.connect().await.unwrap();
    // As after a T3 Code restart: the id the client holds is unknown.
    mock.lock().unwrap().session = 41;
    client.list_projects().await.unwrap();
    let mock = mock.lock().unwrap();
    assert_eq!((mock.session, mock.calls.len()), (42, 1));
}

#[tokio::test]
async fn missing_revoked_expired_or_foreign_credentials_need_authorization() {
    let mock = serve(Mock {
        tokens: vec![TOKEN.into()],
        ..Mock::default()
    })
    .await;
    let mut expired = credential("", TOKEN);
    expired["expires_at"] = json!(1_000);
    for stored in [None, Some(credential("", "revoked")), Some(expired)] {
        let (client, _) = client(&mock, stored);
        assert!(matches!(
            client.connect().await,
            Err(Error::AuthRequired(_))
        ));
    }
    // A credential for another endpoint is never sent here.
    let (client, secrets) = client(&mock, None);
    let foreign = credential("http://127.0.0.1:1/mcp", TOKEN).to_string();
    secrets.set(KEY_T3_CREDENTIAL, &foreign).unwrap();
    assert!(matches!(
        client.connect().await,
        Err(Error::AuthRequired(_))
    ));
    assert_eq!(mock.lock().unwrap().session, 0);
}

#[tokio::test]
async fn a_closed_port_means_t3_code_is_not_running() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let mock = Arc::new(StdMutex::new(Mock {
        base,
        ..Mock::default()
    }));
    let (client, _) = client(&mock, Some(credential("", TOKEN)));
    for result in [
        client.connect().await.map(|_| ()),
        client.login(false, &|_| {}).await,
    ] {
        match result {
            Err(Error::NotConnected(message)) => assert!(message.contains("not running")),
            other => panic!("{other:?}"),
        }
    }
}

/// Plays the browser: approves the request and follows the redirect.
async fn login(
    mock: &Shared,
    client: &T3Client,
    forge: fn(&mut HashMap<String, String>),
) -> Result<()> {
    let (sender, mut url) = tokio::sync::mpsc::unbounded_channel();
    let on_url = move |url: &str| sender.send(url.to_owned()).unwrap();
    let browser = async {
        let url = Url::parse(&url.recv().await.unwrap()).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(query["scope"], "orchestration:read orchestration:operate");
        assert_eq!(query["code_challenge_method"], "S256");
        let issuer = {
            let mut mock = mock.lock().unwrap();
            mock.challenge = Some(query["code_challenge"].clone());
            mock.base.clone()
        };
        let mut answer = HashMap::from([
            ("code".to_owned(), "code-1".to_owned()),
            ("state".to_owned(), query["state"].clone()),
            ("iss".to_owned(), issuer),
        ]);
        forge(&mut answer);
        let redirect = Url::parse(&query["redirect_uri"]).unwrap();
        // A spare connection that never sends anything must not block.
        let address = format!("127.0.0.1:{}", redirect.port().unwrap());
        let _idle = TcpStream::connect(address).await.unwrap();
        let redirect = Url::parse_with_params(redirect.as_str(), answer).unwrap();
        http_client()
            .get(redirect)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    tokio::join!(client.login(false, &on_url), browser).0
}

#[tokio::test]
async fn login_stores_the_shared_credential_format_and_logout_revokes_it() {
    let mock = serve(Mock::default()).await;
    let (client, secrets) = client(&mock, None);
    login(&mock, &client, |_| {}).await.unwrap();
    let stored = secrets.get(KEY_T3_CREDENTIAL).unwrap().unwrap();
    let mut stored: Value = serde_json::from_str(&stored).unwrap();
    assert!(stored["expires_at"].take().is_i64());
    assert_eq!(
        stored,
        json!({"endpoint": format!("{}/mcp", mock.lock().unwrap().base), "access_token": TOKEN,
               "token_type": "Bearer", "client_id": "client-1", "scope": "orchestration:read",
               "expires_at": null, "refresh_token": null})
    );
    client.connect().await.unwrap();

    client.logout().await.unwrap();
    assert_eq!(mock.lock().unwrap().revoked, [TOKEN]);
    assert_eq!(secrets.get(KEY_T3_CREDENTIAL).unwrap(), None);
    assert!(matches!(
        client.connect().await,
        Err(Error::AuthRequired(_))
    ));
}

#[tokio::test]
async fn login_rejects_forged_redirects_and_a_wrong_pkce_challenge() {
    let forgeries: [fn(&mut HashMap<String, String>); 4] = [
        |a| *a.get_mut("state").unwrap() = "forged".into(),
        |a| *a.get_mut("iss").unwrap() = "http://127.0.0.1:1".into(),
        |a| *a.get_mut("code").unwrap() = "stolen".into(),
        |a| {
            a.remove("code");
            a.insert("error".into(), "access_denied".into());
        },
    ];
    for forge in forgeries {
        let mock = serve(Mock::default()).await;
        let (client, secrets) = client(&mock, None);
        let result = login(&mock, &client, forge).await;
        assert!(matches!(result, Err(Error::AuthRequired(_))), "{result:?}");
        assert_eq!(secrets.get(KEY_T3_CREDENTIAL).unwrap(), None);
        assert!(mock.lock().unwrap().tokens.is_empty());
    }
}

#[tokio::test]
async fn login_gives_up_without_a_redirect() {
    let mock = serve(Mock::default()).await;
    let (client, _) = client(&mock, None);
    let mut client = Arc::into_inner(client).unwrap();
    client.login_patience = Duration::from_millis(50);
    match client.login(false, &|_| {}).await {
        Err(Error::AuthRequired(message)) => assert!(message.contains("in time")),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_refresh_token_is_used_when_the_server_ever_issued_one() {
    let mock = serve(Mock {
        issue_refresh_token: true,
        ..Mock::default()
    })
    .await;
    let (client, secrets) = client(&mock, None);
    login(&mock, &client, |_| {}).await.unwrap();
    client.connect().await.unwrap();
    // The server drops the access token; only the refresh token still works.
    mock.lock().unwrap().tokens = vec![String::new()];
    client.connect().await.unwrap();
    let stored = secrets.get(KEY_T3_CREDENTIAL).unwrap().unwrap();
    assert!(stored.contains("mock-token-2") && stored.contains("refresh-1"));
}

#[tokio::test]
async fn index_source_lists_open_threads_reads_snippets_and_pr_checks() {
    let open = json!({
        "threadId": "t1",
        "projectId": "p1",
        "title": "PR 2 cache",
        "status": "completed",
        "updatedAt": "2026-12-17T12:00:00Z",
        "settled": false,
        "snoozed": false,
        "pinned": true,
        "waitingForInput": false,
        "pullRequests": [{
            "host": "github.com",
            "number": 42,
            "state": "open",
            "repository": "alex/t3-voice",
            "url": "https://github.com/alex/t3-voice/pull/42",
            "source": "created",
            "watching": false,
            "watchStartedAt": null
        }]
    });
    let settled = json!({
        "threadId": "t2",
        "projectId": "p1",
        "title": "Done",
        "status": "completed",
        "updatedAt": "2026-12-17T11:00:00Z",
        "settled": true,
        "snoozed": false
    });
    let read_page = structured(json!({
        "thread": {
            "threadId": "t1",
            "projectId": "p1",
            "title": "PR 2 cache",
            "status": "completed",
            "updatedAt": "2026-12-17T12:00:00Z",
            "pendingRequestCount": 0
        },
        "recentRuns": [
            { "ordinal": 1, "status": "completed" },
            { "ordinal": 2, "status": "failed" }
        ],
        "items": [
            { "position": 1, "type": "user_message", "text": "Bouw cache" },
            { "position": 2, "type": "assistant_message", "text": "## Klaar\nAlles draait." }
        ],
        "nextPosition": 3,
        "hasMore": false,
        "earlierPosition": null
    }));
    let pr_read = structured(json!({
        "host": "github.com",
        "repository": "alex/t3-voice",
        "number": 42,
        "url": "https://github.com/alex/t3-voice/pull/42",
        "state": "open",
        "checks": {
            "passed": 2,
            "pending": 0,
            "failed": ["clippy"]
        }
    }));

    let (mock, client) = connected(Mock {
        results: results([
            (
                "t3_thread_list",
                vec![structured(
                    json!({"threads": [open, settled], "nextCursor": null}),
                )],
            ),
            ("t3_thread_read", vec![read_page]),
            ("pull_request_read", vec![pr_read]),
        ]),
        ..Mock::default()
    })
    .await;

    let listed = IndexSource::open_threads(client.as_ref()).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].thread_id, "t1");
    assert_eq!(listed[0].pinned, Some(true));
    let prs = listed[0].pull_requests.as_ref().unwrap();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0].number, 42);
    assert_eq!(prs[0].checks, None);

    let snippet = IndexSource::read_thread_snippet(client.as_ref(), "t1", 400)
        .await
        .unwrap();
    assert_eq!(snippet.latest_run_status.as_deref(), Some("failed"));
    assert_eq!(
        snippet.last_message_snippet.as_deref(),
        Some("Klaar. Alles draait.")
    );

    let pr_status =
        IndexSource::read_pr_status(client.as_ref(), Some("github.com"), "alex/t3-voice", 42)
            .await
            .unwrap();
    assert_eq!(pr_status.state.as_deref(), Some("open"));
    assert_eq!(pr_status.checks.as_deref(), Some("failing"));

    let calls = &mock.lock().unwrap().calls;
    assert_eq!(
        calls[0].1,
        json!({
            "allProjects": true,
            "settled": false,
            "snoozed": false,
            "includeSubagents": false,
            "limit": 100
        })
    );
    assert_eq!(
        calls[1].1,
        json!({
            "threadId": "t1",
            "view": "messages",
            "limit": 2,
            "maxCharsPerItem": 400,
            "runLimit": 1
        })
    );
    assert_eq!(
        calls[2].1,
        json!({
            "repository": "alex/t3-voice",
            "number": 42
        })
    );
}

#[tokio::test]
async fn oauth_pr_read_rejection_falls_back_to_read_only_gh_cli() {
    let oauth_reject = json!({
        "isError": true,
        "content": [{
            "type": "text",
            "text": "{\"code\":\"invalid_request\",\"message\":\"pull_request_read requires a current thread\"}"
        }]
    });
    let (_, client) = connected(Mock {
        results: results([("pull_request_read", vec![oauth_reject])]),
        ..Mock::default()
    })
    .await;

    // Create a local mock `gh` script that records its arguments so this test
    // verifies the host-qualified repo slug and never hits the network.
    let dir = std::env::temp_dir().join(format!("t3voice-gh-mock-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let args_log = dir.join("args.txt");
    let script = dir.join("gh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '{{\"state\":\"OPEN\",\"statusCheckRollup\":[{{\"__typename\":\"CheckRun\",\"status\":\"COMPLETED\",\"conclusion\":\"FAILURE\"}}]}}'\n",
            args_log.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let mut client = Arc::into_inner(client).unwrap();
    client.gh_bin = Some(script.clone().into_os_string());

    let status = IndexSource::read_pr_status(&client, Some("github.com"), "alex/t3-voice", 42)
        .await
        .unwrap();
    assert_eq!(status.state.as_deref(), Some("open"));
    assert_eq!(status.checks.as_deref(), Some("failing"));

    let recorded_args: Vec<String> = std::fs::read_to_string(&args_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        recorded_args,
        vec![
            "pr",
            "view",
            "42",
            "--repo",
            "github.com/alex/t3-voice",
            "--json",
            "state,statusCheckRollup",
        ]
    );

    // Non-GitHub hosts, unknown hosts (`None`), and invalid repo slugs must never invoke `gh`.
    assert!(
        IndexSource::read_pr_status(&client, None, "alex/t3-voice", 42)
            .await
            .is_err()
    );
    assert!(
        IndexSource::read_pr_status(&client, Some("gitlab.com"), "alex/t3-voice", 42)
            .await
            .is_err()
    );
    assert!(
        IndexSource::read_pr_status(&client, Some("github.com"), "--evil/repo", 42)
            .await
            .is_err()
    );

    // `ToolServer::read_github_pr_checks` uses the same validated `gh` path,
    // while raw `ToolServer::call("pull_request_read", ...)` does not silently
    // assume omitted host means github.com.
    let gh_status = ToolServer::read_github_pr_checks(&client, "alex/t3-voice", 42)
        .await
        .unwrap();
    assert_eq!(gh_status.state.as_deref(), Some("open"));
    assert_eq!(gh_status.checks.as_deref(), Some("failing"));
    assert!(!gh_status.checks_incomplete);
    assert!(
        ToolServer::call(
            &client,
            "pull_request_read",
            json!({"repository": "alex/t3-voice", "number": 42, "include": ["checks"]}),
            READ_TIMEOUT,
        )
        .await
        .is_err()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn partial_pr_checks_from_mcp_are_flagged_incomplete() {
    let partial = json!({
        "content": [{
            "type": "text",
            "text": json!({
                "state": "open",
                "checks": { "passed": 1, "failed": [], "pending": 0, "incomplete": true }
            }).to_string()
        }]
    });
    let (_, client) = connected(Mock {
        results: results([("pull_request_read", vec![partial])]),
        ..Mock::default()
    })
    .await;
    let status =
        IndexSource::read_pr_status(client.as_ref(), Some("github.com"), "alex/t3-voice", 42)
            .await
            .unwrap();
    assert_eq!(status.state.as_deref(), Some("open"));
    assert_eq!(status.checks.as_deref(), Some("passing"));
    assert!(status.checks_incomplete);
}

#[test]
fn truncated_snippets_drop_trailing_partial_token_and_omits_cut_credentials() {
    // Truncated normal Dutch answer keeps complete words before the edge.
    let ok = snippet_from_items(
        &[json!({
            "position": 2,
            "type": "assistant_message",
            "text": "De bouw is geslaagd en alle tests zijn groen geword",
            "textTruncated": true
        })],
        400,
    );
    assert_eq!(
        ok.as_deref(),
        Some("De bouw is geslaagd en alle tests zijn groen.")
    );

    // Truncated JWT cut before the second dot is omitted completely.
    let cut_jwt = snippet_from_items(
        &[json!({
            "position": 2,
            "type": "assistant_message",
            "text": "Token is eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM",
            "textTruncated": true
        })],
        400,
    );
    assert_eq!(cut_jwt, None);

    // Truncated message ending on a dangling credential label is omitted.
    let dangling = snippet_from_items(
        &[json!({
            "position": 2,
            "type": "assistant_message",
            "text": "Gebruik dit wachtwoord password: cut",
            "textTruncated": true
        })],
        400,
    );
    assert_eq!(dangling, None);
}
