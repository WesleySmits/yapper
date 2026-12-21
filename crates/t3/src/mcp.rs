//! MCP over Streamable HTTP: one JSON-RPC message per `POST`, answered with
//! plain JSON or with a server-sent-event stream.

use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use t3voice_core::{Error, Result, active_locale, t, tf};

/// Offered in `initialize`; the server's answer decides what is used after.
const PROTOCOL_VERSION: &str = "2025-06-18";
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Launching prepares a workspace before it answers, which can take a while.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// `t3_thread_wait` holds its answer for up to 45 seconds.
pub(crate) const WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_PAGES: usize = 50;

/// A negotiated MCP session.
#[derive(Clone, Debug)]
pub(crate) struct Session {
    id: Option<String>,
    pub protocol_version: String,
    pub server_name: String,
    pub server_version: String,
}

/// Failures the caller can act on, next to the ones it can only report.
#[derive(Debug)]
pub(crate) enum Failure {
    Unauthorized,
    SessionRejected,
    Other(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Failure::Other(error)
    }
}

pub(crate) struct Mcp {
    http: reqwest::Client,
    endpoint: String,
    client_name: String,
    next_id: AtomicU64,
}

pub(crate) fn http_client() -> reqwest::Client {
    // No redirects and no proxy: the bearer token goes to the configured
    // endpoint and nowhere else.
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .expect("HTTP client without TLS options always builds")
}

/// Never includes the URL or body, only what kind of failure it was.
pub(crate) fn network_error(error: reqwest::Error) -> Error {
    let locale = active_locale();
    if error.is_connect() {
        Error::NotConnected(t(locale, "t3.mcp.not_connected").into())
    } else if error.is_timeout() {
        Error::Network(t(locale, "t3.mcp.timeout").into())
    } else {
        Error::Network(t(locale, "t3.mcp.interrupted").into())
    }
}

fn hide(text: &str, token: &str) -> String {
    if token.is_empty() {
        text.to_owned()
    } else {
        text.replace(token, "[verborgen]")
    }
}

/// Server text on its way into an error: one line, bounded, without the token.
fn clean(message: &str, token: &str) -> String {
    let line = hide(message, token)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if line.chars().count() > 300 {
        line.chars().take(299).chain(['…']).collect()
    } else {
        line
    }
}

impl Mcp {
    pub fn new(http: reqwest::Client, endpoint: String, client_name: String) -> Self {
        Self {
            http,
            endpoint,
            client_name,
            next_id: AtomicU64::new(1),
        }
    }

    pub async fn initialize(&self, token: &str) -> Result<Session, Failure> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": self.client_name, "version": env!("CARGO_PKG_VERSION")},
        });
        let (result, id) = self
            .request(token, None, "initialize", params, READ_TIMEOUT)
            .await?;
        let locale = active_locale();
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let session = Session {
            id,
            protocol_version: text(&result["protocolVersion"])
                .ok_or_else(|| Error::Protocol(t(locale, "t3.mcp.no_protocol_version").into()))?,
            server_name: text(&result["serverInfo"]["name"]).unwrap_or_default(),
            server_version: text(&result["serverInfo"]["version"]).unwrap_or_default(),
        };
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        self.post(token, Some(&session), &note, READ_TIMEOUT)
            .await?;
        Ok(session)
    }

    /// Every tool object from `tools/list`, as the server describes it.
    pub async fn tools(&self, token: &str, session: &Session) -> Result<Vec<Value>, Failure> {
        let mut all = Vec::new();
        let mut params = json!({});
        for _ in 0..MAX_PAGES {
            let (mut result, _) = self
                .request(token, Some(session), "tools/list", params, READ_TIMEOUT)
                .await?;
            match result["tools"].take() {
                Value::Array(tools) => all.extend(tools),
                _ => {
                    return Err(
                        Error::Protocol(t(active_locale(), "t3.mcp.no_tool_list").into()).into(),
                    );
                }
            }
            match result["nextCursor"].as_str() {
                Some(cursor) => params = json!({"cursor": cursor}),
                None => return Ok(all),
            }
        }
        Err(Error::Protocol(t(active_locale(), "t3.mcp.too_many_pages").into()).into())
    }

    /// The tool's result text: `structuredContent` as compact JSON when there
    /// is any, otherwise the joined text content. Never contains the token.
    pub async fn call_tool(
        &self,
        token: &str,
        session: &Session,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<String, Failure> {
        let params = json!({"name": name, "arguments": arguments});
        let (result, _) = self
            .request(token, Some(session), "tools/call", params, timeout)
            .await?;
        let text = result["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let structured = &result["structuredContent"];
        if result["isError"] == true {
            let data = match structured {
                Value::Null => serde_json::from_str(&text).unwrap_or_default(),
                value => value.clone(),
            };
            let message = data["message"]
                .as_str()
                .or(data["error"]["message"].as_str())
                .unwrap_or(&text);
            let message = clean(message, token);
            return Err(Error::Protocol(if message.is_empty() {
                tf(
                    active_locale(),
                    "t3.mcp.tool_failed_no_reason",
                    &[("tool", name)],
                )
            } else {
                message
            })
            .into());
        }
        let text = match structured {
            Value::Null => text,
            value => value.to_string(),
        };
        Ok(hide(&text, token))
    }

    async fn request(
        &self,
        token: &str,
        session: Option<&Session>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(Value, Option<String>), Failure> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let response = self.post(token, session, &body, timeout).await?;
        let session_id = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let locale = active_locale();
        let mut reply = read_reply(response, id).await?;
        if let Some(error) = reply.get("error") {
            let message = error["message"]
                .as_str()
                .unwrap_or_else(|| t(locale, "t3.mcp.unknown_error"));
            return Err(Error::Protocol(clean(message, token)).into());
        }
        match reply.get_mut("result") {
            Some(result) => Ok((result.take(), session_id)),
            None => Err(Error::Protocol(t(locale, "t3.mcp.no_result").into()).into()),
        }
    }

    async fn post(
        &self,
        token: &str,
        session: Option<&Session>,
        body: &Value,
        timeout: Duration,
    ) -> Result<reqwest::Response, Failure> {
        let mut request = self
            .http
            .post(&self.endpoint)
            .timeout(timeout)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .bearer_auth(token)
            .body(body.to_string());
        if let Some(session) = session {
            request = request.header("mcp-protocol-version", &session.protocol_version);
            if let Some(id) = &session.id {
                request = request.header("mcp-session-id", id);
            }
        }
        let response = request.send().await.map_err(network_error)?;
        let status = response.status().as_u16();
        let has_session = session.is_some_and(|s| s.id.is_some());
        let locale = active_locale();
        match status {
            200..=299 => Ok(response),
            401 => Err(Failure::Unauthorized),
            403 => Err(Error::AuthRequired(t(locale, "t3.mcp.insufficient_scope").into()).into()),
            404 if has_session => Err(Failure::SessionRejected),
            400 if has_session => {
                let text = response.text().await.unwrap_or_default().to_lowercase();
                if text.contains("session") {
                    Err(Failure::SessionRejected)
                } else {
                    Err(Error::Protocol(t(locale, "t3.mcp.http_400").into()).into())
                }
            }
            _ => {
                let status_s = status.to_string();
                Err(
                    Error::Protocol(tf(locale, "t3.mcp.http_status", &[("status", &status_s)]))
                        .into(),
                )
            }
        }
    }
}

/// The JSON-RPC response with `id`. Other messages on an event stream
/// (notifications, server requests) are skipped.
async fn read_reply(mut response: reqwest::Response, id: u64) -> Result<Value> {
    let is_reply =
        |m: &Value| m["id"] == id && (m.get("result").is_some() || m.get("error").is_some());
    let streamed = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    let locale = active_locale();
    if !streamed {
        let bytes = response.bytes().await.map_err(network_error)?;
        let message: Value = serde_json::from_slice(&bytes)
            .map_err(|_| Error::Protocol(t(locale, "t3.mcp.invalid_json").into()))?;
        return match message {
            Value::Array(batch) => batch.into_iter().find(is_reply),
            // An error about an unreadable request carries `id: null`.
            single if is_reply(&single) || single.get("error").is_some() => Some(single),
            _ => None,
        }
        .ok_or_else(|| Error::Protocol(t(locale, "t3.mcp.mismatched_reply").into()));
    }
    let mut events = EventBuffer::default();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        for data in events.push(&chunk) {
            if let Ok(message) = serde_json::from_str::<Value>(&data)
                && is_reply(&message)
            {
                return Ok(message);
            }
        }
    }
    Err(Error::Protocol(t(locale, "t3.mcp.stream_ended").into()))
}

/// Splits a server-sent-event byte stream into the `data` of each event.
#[derive(Default)]
struct EventBuffer {
    line: Vec<u8>,
    data: Vec<String>,
}

impl EventBuffer {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        for &byte in chunk {
            if byte != b'\n' {
                self.line.push(byte);
                continue;
            }
            let line = String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned();
            let line = line.strip_suffix('\r').unwrap_or(&line);
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(std::mem::take(&mut self.data).join("\n"));
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                self.data
                    .push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_survive_any_chunking() {
        let stream = "event: message\r\ndata: {\"a\":\r\ndata: \"é\"}\r\n\r\n: ping\n\ndata: x\n\n";
        for size in 1..stream.len() {
            let mut buffer = EventBuffer::default();
            let events: Vec<_> = stream
                .as_bytes()
                .chunks(size)
                .flat_map(|c| buffer.push(c))
                .collect();
            assert_eq!(events, ["{\"a\":\n\"é\"}", "x"]);
        }
    }

    #[test]
    fn server_text_is_bounded_and_never_echoes_the_token() {
        let text = clean(&format!("bad tok-123\n{}", "x".repeat(500)), "tok-123");
        assert!(text.starts_with("bad [verborgen] x") && text.chars().count() == 300);
    }
}
