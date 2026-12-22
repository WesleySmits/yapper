//! [`T3Client`]: T3 Code's tools, raw behind [`ToolServer`] and as threads and
//! projects behind the [`T3`] contract.

use crate::host::{Tool, ToolServer};
use crate::index::{
    self, IndexSource, ListedThread, PullRequestInfo, PullRequestStatus, ThreadSnippet,
};
use crate::mcp::{Failure, Mcp, READ_TIMEOUT, Session, WRITE_TIMEOUT, http_client};
use crate::oauth::{self, Credential};
use crate::speech;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use t3voice_core::redact::{contains_credential, ends_with_dangling_credential};
use t3voice_core::secrets::{KEY_T3_CREDENTIAL, SecretStore};
use t3voice_core::{
    Error, ProjectRef, Result, T3, T3Info, ThreadDigest, ThreadRef, active_locale, logln, t, tf,
};
use tokio::sync::Mutex;

/// The local T3 Code server's MCP endpoint on this Mac.
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:3773/mcp";
const LOGIN_PATIENCE: Duration = Duration::from_secs(5 * 60);
const PAGE: usize = 100;
const MAX_PAGES: usize = 50;

#[derive(Clone, Debug)]
pub struct T3Config {
    pub endpoint: String,
    /// Shown on T3 Code's approval page and in its connections list.
    pub client_name: String,
}

impl Default for T3Config {
    fn default() -> Self {
        Self {
            endpoint: DEFAULT_ENDPOINT.into(),
            client_name: "Yapper".into(),
        }
    }
}

/// MCP client for T3 Code. Reads and writes its credential under
/// `secrets::KEY_T3_CREDENTIAL`.
pub struct T3Client {
    config: T3Config,
    secrets: Arc<dyn SecretStore>,
    http: reqwest::Client,
    mcp: Mcp,
    /// Cached so that not every call starts a Keychain process.
    credential: Mutex<Option<Credential>>,
    session: Mutex<Option<Session>>,
    login_patience: Duration,
    /// Optional `gh` executable used as a read-only fallback when T3 Code's
    /// OAuth MCP session rejects `pull_request_read` for lacking a current thread.
    gh_bin: Option<OsString>,
}

/// What [`T3Client::exchange`] runs inside an authorized session.
enum Operation<'a> {
    ListTools,
    CallTool {
        tool: &'a str,
        arguments: Value,
        timeout: Duration,
    },
}

fn auth_needed() -> Error {
    Error::AuthRequired(t(active_locale(), "t3.auth_needed").into())
}

impl T3Client {
    pub fn new(config: T3Config, secrets: Arc<dyn SecretStore>) -> Self {
        let http = http_client();
        let mcp = Mcp::new(
            http.clone(),
            config.endpoint.clone(),
            config.client_name.clone(),
        );
        Self {
            config,
            secrets,
            http,
            mcp,
            credential: Mutex::new(None),
            session: Mutex::new(None),
            login_patience: LOGIN_PATIENCE,
            gh_bin: default_gh_bin(),
        }
    }

    /// Runs the OAuth authorization-code + PKCE flow against the endpoint's
    /// authorization server: registers the client, opens the approval page in
    /// the default browser (or only returns its URL through `on_url` when
    /// `open_browser` is false), waits for the loopback redirect, exchanges the
    /// code, and stores the credential.
    pub async fn login(
        &self,
        open_browser: bool,
        on_url: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<()> {
        let credential = oauth::login(
            &self.http,
            oauth::LoginRequest {
                endpoint: &self.config.endpoint,
                client_name: &self.config.client_name,
                open_browser,
                on_url,
                patience: self.login_patience,
            },
        )
        .await?;
        let mut cached = self.credential.lock().await;
        self.store(&credential).await?;
        *cached = Some(credential);
        *self.session.lock().await = None;
        Ok(())
    }

    /// Removes the stored credential (and revokes it when the server allows).
    pub async fn logout(&self) -> Result<()> {
        let mut cached = self.credential.lock().await;
        // An unreadable item is still deleted below.
        if let Ok(Some(credential)) = self.load().await
            && let Err(error) = oauth::revoke(&self.http, &credential).await
        {
            logln!(
                "koppeling lokaal verwijderd, intrekken bij T3 Code lukte niet: {}",
                t3voice_core::redact::redact_text(&error.to_string())
            );
        }
        *cached = None;
        *self.session.lock().await = None;
        self.keychain(|secrets| secrets.delete(KEY_T3_CREDENTIAL))
            .await
    }

    /// The Keychain runs a subprocess, so it stays off the async threads.
    async fn keychain<T: Send + 'static>(
        &self,
        run: impl FnOnce(&dyn SecretStore) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let secrets = self.secrets.clone();
        tokio::task::spawn_blocking(move || run(secrets.as_ref()))
            .await
            .map_err(|_| Error::Other(t(active_locale(), "t3.keychain_aborted").into()))?
    }

    /// The stored credential, if it belongs to the configured endpoint.
    async fn load(&self) -> Result<Option<Credential>> {
        let Some(text) = self.keychain(|s| s.get(KEY_T3_CREDENTIAL)).await? else {
            return Ok(None);
        };
        let credential: Credential = serde_json::from_str(&text).map_err(|_| {
            Error::AuthRequired(t(active_locale(), "t3.credential_unreadable").into())
        })?;
        Ok((credential.endpoint == self.config.endpoint).then_some(credential))
    }

    async fn store(&self, credential: &Credential) -> Result<()> {
        let json = credential.to_json();
        self.keychain(move |s| s.set(KEY_T3_CREDENTIAL, &json))
            .await
    }

    /// A usable access token. `rejected` is the token the server just refused.
    async fn token(&self, rejected: Option<&str>) -> Result<String> {
        let usable = |c: &Credential| !c.expired() && Some(c.access_token.as_str()) != rejected;
        let mut cached = self.credential.lock().await;
        if let Some(credential) = cached.as_ref().filter(|c| usable(c)) {
            return Ok(credential.access_token.clone());
        }
        // Another process may have stored a newer credential meanwhile.
        *cached = None;
        let stored = self.load().await?.ok_or_else(auth_needed)?;
        let credential = if usable(&stored) {
            stored
        } else {
            // Run OAuth token refresh + Keychain persistence in a detached task
            // so cancelling a background index sync mid-refresh never drops a
            // rotated refresh token before it is saved.
            let http = self.http.clone();
            let secrets = self.secrets.clone();
            tokio::spawn(async move {
                let locale = active_locale();
                let fresh = oauth::refresh(&http, &stored).await?.ok_or_else(|| {
                    Error::AuthRequired(t(locale, "t3.connection_expired").into())
                })?;
                let json = fresh.to_json();
                tokio::task::spawn_blocking(move || secrets.set(KEY_T3_CREDENTIAL, &json))
                    .await
                    .map_err(|_| Error::Other(t(locale, "t3.keychain_aborted").into()))??;
                Ok::<_, Error>(fresh)
            })
            .await
            .map_err(|_| Error::Other(t(active_locale(), "t3.refresh_aborted").into()))??
        };
        let token = credential.access_token.clone();
        *cached = Some(credential);
        Ok(token)
    }

    async fn session(&self, token: &str) -> Result<Session, Failure> {
        let mut slot = self.session.lock().await;
        if let Some(session) = slot.as_ref() {
            return Ok(session.clone());
        }
        let session = self.mcp.initialize(token).await?;
        *slot = Some(session.clone());
        Ok(session)
    }

    /// Runs one exchange, renewing a rejected session or token at most once
    /// each. Both rejections happen before the server acts on the message, so
    /// the repeat cannot start or send anything twice.
    async fn exchange(&self, operation: Operation<'_>) -> Result<(Session, Value)> {
        let (mut renewed_session, mut renewed_token) = (false, false);
        let mut token = self.token(None).await?;
        loop {
            let outcome = match self.session(&token).await {
                Ok(session) => self
                    .perform(&token, &session, &operation)
                    .await
                    .map(|value| (session, value)),
                Err(failure) => Err(failure),
            };
            match outcome {
                Ok(value) => return Ok(value),
                Err(Failure::Other(error)) => return Err(error),
                Err(Failure::SessionRejected) if !renewed_session => renewed_session = true,
                Err(Failure::Unauthorized) if !renewed_token => {
                    renewed_token = true;
                    token = self.token(Some(&token)).await?;
                }
                Err(Failure::SessionRejected) => {
                    return Err(Error::Protocol(
                        t(active_locale(), "t3.session_rejected").into(),
                    ));
                }
                Err(Failure::Unauthorized) => {
                    return Err(Error::AuthRequired(
                        t(active_locale(), "t3.connection_rejected").into(),
                    ));
                }
            }
            *self.session.lock().await = None;
        }
    }

    async fn perform(
        &self,
        token: &str,
        session: &Session,
        operation: &Operation<'_>,
    ) -> Result<Value, Failure> {
        match operation {
            Operation::ListTools => Ok(Value::Array(self.mcp.tools(token, session).await?)),
            Operation::CallTool {
                tool,
                arguments,
                timeout,
            } => self
                .mcp
                .call_tool(token, session, tool, arguments.clone(), *timeout)
                .await
                .map(Value::String),
        }
    }
    async fn call_mcp(&self, tool: &str, arguments: Value, timeout: Duration) -> Result<String> {
        let operation = Operation::CallTool {
            tool,
            arguments,
            timeout,
        };
        match self.exchange(operation).await?.1 {
            Value::String(text) => Ok(text),
            other => Ok(other.to_string()),
        }
    }
}

#[async_trait::async_trait]
impl ToolServer for T3Client {
    async fn catalogue(&self) -> Result<Vec<Tool>> {
        let (_, tools) = self.exchange(Operation::ListTools).await?;
        Ok(tools
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Tool::parse)
            .collect())
    }

    async fn call(&self, tool: &str, arguments: Value, timeout: Duration) -> Result<String> {
        self.call_mcp(tool, arguments, timeout).await
    }

    async fn read_github_pr_checks(
        &self,
        repository: &str,
        number: u64,
    ) -> Result<PullRequestStatus> {
        let Some(gh_bin) = &self.gh_bin else {
            return Err(Error::NotConnected(
                t(active_locale(), "t3.gh_unavailable").into(),
            ));
        };
        if !is_valid_github_repo(repository) {
            return Err(Error::Protocol(
                t(active_locale(), "t3.invalid_github_repo").into(),
            ));
        }
        read_pr_status_via_gh(gh_bin, repository, number).await
    }
}

/// A call whose result has to be a JSON object.
async fn call_json(
    server: &dyn ToolServer,
    tool: &str,
    arguments: Value,
    timeout: Duration,
) -> Result<Value> {
    let text = server.call(tool, arguments, timeout).await?;
    serde_json::from_str(&text)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| {
            Error::Protocol(tf(
                active_locale(),
                "t3.unreadable_tool_result",
                &[("tool", tool)],
            ))
        })
}

/// A thread, on a linked environment when `environment` is set.
#[derive(Clone, Copy)]
pub(crate) struct ThreadAddress<'a> {
    pub environment: Option<&'a str>,
    pub id: &'a str,
}

async fn read_items(
    server: &dyn ToolServer,
    address: ThreadAddress<'_>,
    mut arguments: Value,
) -> Result<(Value, Vec<Value>)> {
    arguments["threadId"] = json!(address.id);
    if let Some(environment) = address.environment {
        arguments["environmentId"] = json!(environment);
    }
    let mut page = call_json(server, "t3_thread_read", arguments, READ_TIMEOUT).await?;
    let mut items = take_array(&mut page, "items", "t3_thread_read")?;
    // Do not rely on the order within a page; callers want the newest first.
    items.sort_by_key(|item| std::cmp::Reverse(item["position"].as_u64()));
    Ok((page, items))
}

/// What the thread is waiting for the user to answer.
async fn pending_text(server: &dyn ToolServer, address: ThreadAddress<'_>) -> Result<String> {
    let arguments = json!({
        "view": "activity", "limit": PAGE, "maxCharsPerItem": 4000, "runLimit": 1,
    });
    let (_, items) = read_items(server, address, arguments).await?;
    let locale = active_locale();
    Ok(items
        .iter()
        .filter(|item| {
            !matches!(
                item["status"].as_str(),
                Some("completed" | "failed" | "cancelled" | "interrupted")
            )
        })
        .find_map(|item| {
            let text = item["text"].as_str()?;
            match item["type"].as_str()? {
                "user_input_request" => question_text(text),
                "approval_request" => Some(tf(locale, "t3.approval_requested", &[("text", text)])),
                _ => None,
            }
        })
        .unwrap_or_else(|| t(locale, "t3.pending_generic").into()))
}

/// The state of a thread with its newest answer and open question.
pub(crate) async fn read_digest(
    server: &dyn ToolServer,
    address: ThreadAddress<'_>,
) -> Result<ThreadDigest> {
    let mut arguments = json!({
        "view": "messages",
        "limit": 20, "maxCharsPerItem": 8000, "runLimit": 1,
    });
    let (first, mut items) = read_items(server, address, arguments.clone()).await?;
    let mut earlier = first["earlierPosition"].clone();
    let mut latest_assistant_text = None;
    // A few pages back is enough; older text says nothing about now.
    for page in 0..3 {
        latest_assistant_text = items
            .iter()
            .filter(|item| item["type"] == "assistant_message")
            .find_map(|item| text(&item["text"]).filter(|t| !t.trim().is_empty()));
        if latest_assistant_text.is_some() || earlier.is_null() || page == 2 {
            break;
        }
        arguments["beforePosition"] = earlier;
        let (next, older) = read_items(server, address, arguments.clone()).await?;
        earlier = next["earlierPosition"].clone();
        items = older;
    }
    let thread = thread_ref(&first["thread"])?;
    let pending_question = if first["thread"]["pendingRequestCount"].as_u64() > Some(0) {
        Some(pending_text(server, address).await?)
    } else {
        None
    };
    Ok(ThreadDigest {
        // A turn that is blocked on the user is not producing anything.
        working: pending_question.is_none() && in_progress(thread.state.as_deref()),
        thread,
        latest_assistant_text,
        pending_question,
    })
}

/// The questions of a `user_input_request`: a JSON array with `question` and
/// `options[].label`.
fn question_text(json: &str) -> Option<String> {
    let questions: Vec<Value> = serde_json::from_str(json).ok()?;
    let texts: Vec<_> = questions
        .iter()
        .filter_map(|q| {
            let question = q["question"].as_str()?;
            let options: Vec<_> = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o["label"].as_str())
                .collect();
            Some(if options.is_empty() {
                question.to_owned()
            } else {
                let joined = options.join(", ");
                tf(
                    active_locale(),
                    "t3.question_options",
                    &[("question", question), ("options", &joined)],
                )
            })
        })
        .collect();
    (!texts.is_empty()).then(|| texts.join(" "))
}

fn take_array(page: &mut Value, key: &str, tool: &str) -> Result<Vec<Value>> {
    match page.get_mut(key).map(Value::take) {
        Some(Value::Array(items)) => Ok(items),
        _ => Err(Error::Protocol(tf(
            active_locale(),
            "t3.missing_field",
            &[("tool", tool), ("key", key)],
        ))),
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn thread_ref(value: &Value) -> Result<ThreadRef> {
    Ok(ThreadRef {
        id: text(&value["threadId"])
            .ok_or_else(|| Error::Protocol(t(active_locale(), "t3.thread_missing_id").into()))?,
        title: text(&value["title"]).unwrap_or_default(),
        project_id: text(&value["projectId"]),
        state: text(&value["status"]),
    })
}

/// Statuses in which the latest turn has not ended yet.
fn in_progress(status: Option<&str>) -> bool {
    matches!(
        status,
        Some("preparing" | "queued" | "starting" | "running" | "waiting")
    )
}

fn parse_pull_requests(value: &Value) -> Option<Vec<PullRequestInfo>> {
    let has_pull_requests = value.get("pullRequests").is_some();
    let has_linked = value.get("linkedPullRequest").is_some();
    let mut prs = Vec::new();
    if let Some(array) = value["pullRequests"].as_array() {
        for pr in array {
            if pr["source"].as_str() == Some("stack-dismissed") {
                continue;
            }
            let Some(number) = pr["number"].as_u64() else {
                continue;
            };
            prs.push(PullRequestInfo {
                number,
                state: text(&pr["state"]),
                checks: None,
                checks_unverified: false,
                repository: text(&pr["repository"]),
                host: text(&pr["host"]),
            });
        }
    }
    if prs.is_empty()
        && let Some(linked) = value["linkedPullRequest"].as_object()
        && let Some(number) = linked.get("number").and_then(Value::as_u64)
    {
        let open_count = value["openPullRequestCount"].as_u64();
        let state = match open_count {
            Some(0) => Some("closed".into()),
            _ => Some("open".into()),
        };
        prs.push(PullRequestInfo {
            number,
            state,
            checks: None,
            checks_unverified: false,
            repository: linked
                .get("repository")
                .and_then(Value::as_str)
                .map(str::to_owned),
            host: None,
        });
    }
    if !prs.is_empty() || has_pull_requests || has_linked {
        Some(prs)
    } else {
        None
    }
}

fn listed_thread(value: &Value) -> Result<Option<ListedThread>> {
    if value["settled"].as_bool() == Some(true) || value["snoozed"].as_bool() == Some(true) {
        return Ok(None);
    }
    let thread_id = text(&value["threadId"])
        .ok_or_else(|| Error::Protocol(t(active_locale(), "t3.thread_missing_id").into()))?;
    let updated_at = text(&value["updatedAt"])
        .or_else(|| text(&value["createdAt"]))
        .unwrap_or_default();
    Ok(Some(ListedThread {
        pinned: value["pinned"].as_bool(),
        thread_id,
        project_id: text(&value["projectId"]),
        title: text(&value["title"]).unwrap_or_default(),
        status: text(&value["status"]).unwrap_or_else(|| "idle".into()),
        updated_at,
        waiting_for_input: value["waitingForInput"].as_bool() == Some(true),
        pull_requests: parse_pull_requests(value),
    }))
}

fn snippet_from_items(items: &[Value], max_chars: usize) -> Option<String> {
    let selected = items
        .iter()
        .filter(|item| item["type"] == "assistant_message")
        .find(|item| item["text"].as_str().is_some_and(|t| !t.trim().is_empty()))
        .or_else(|| {
            items
                .iter()
                .find(|item| item["text"].as_str().is_some_and(|t| !t.trim().is_empty()))
        })?;
    let raw = selected["text"].as_str()?;
    let truncated = selected["textTruncated"].as_bool() == Some(true);

    // Check for credentials BEFORE markdown formatting or truncation so a
    // partial or formatted credential can never slip through.
    if contains_credential(raw) {
        return None;
    }
    let inspected = if truncated {
        if ends_with_dangling_credential(raw) {
            return None;
        }
        // Drop the final possibly-split token before the server truncation edge
        // so a credential prefix cut at char 400 cannot survive.
        let at = raw.rfind(char::is_whitespace)?;
        let safe_prefix = raw[..at].trim_end();
        if safe_prefix.is_empty()
            || contains_credential(safe_prefix)
            || ends_with_dangling_credential(safe_prefix)
        {
            return None;
        }
        safe_prefix
    } else {
        raw
    };

    let (plain, _) = speech::plain(inspected);
    let source = if plain.is_empty() {
        inspected.split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        plain
    };
    let (short, _) = speech::shorten(&source, max_chars);
    let clean = index::sanitize_cached_text(&short);
    (!clean.is_empty()).then_some(clean)
}

const GH_TIMEOUT: Duration = Duration::from_secs(10);

fn default_gh_bin() -> Option<OsString> {
    for candidate in ["/opt/homebrew/bin/gh", "/usr/local/bin/gh"] {
        if Path::new(candidate).is_file() {
            return Some(OsString::from(candidate));
        }
    }
    Some(OsString::from("gh"))
}

fn is_github_host(host: Option<&str>) -> bool {
    host.map(str::trim)
        .is_some_and(|h| h.eq_ignore_ascii_case("github.com"))
}

fn is_valid_github_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    if name.contains('/') {
        return false;
    }
    let valid_part = |part: &str| {
        !part.is_empty()
            && !part.starts_with(['-', '.'])
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    valid_part(owner) && valid_part(name)
}

fn parse_gh_pr_status(bytes: &[u8]) -> Result<PullRequestStatus> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| Error::Protocol(t(active_locale(), "t3.gh_invalid_json").into()))?;
    let state = text(&value["state"]).map(|s| s.to_ascii_lowercase());
    let checks = parse_gh_rollup(value["statusCheckRollup"].as_array());
    Ok(PullRequestStatus {
        state,
        checks,
        checks_incomplete: false,
    })
}

fn parse_gh_rollup(rollup: Option<&Vec<Value>>) -> Option<String> {
    let entries = rollup?;
    if entries.is_empty() {
        return None;
    }
    let mut has_pending = false;
    let mut has_passing = false;
    for entry in entries {
        let conclusion = entry["conclusion"].as_str().map(str::to_ascii_uppercase);
        let status = entry["status"].as_str().map(str::to_ascii_uppercase);
        let state = entry["state"].as_str().map(str::to_ascii_uppercase);

        if matches!(
            conclusion.as_deref(),
            Some(
                "FAILURE"
                    | "TIMED_OUT"
                    | "CANCELLED"
                    | "ACTION_REQUIRED"
                    | "STARTUP_FAILURE"
                    | "STALE"
            )
        ) || matches!(state.as_deref(), Some("FAILURE" | "ERROR"))
        {
            return Some("failing".into());
        }
        if matches!(
            status.as_deref(),
            Some("QUEUED" | "IN_PROGRESS" | "WAITING" | "PENDING" | "REQUESTED")
        ) || matches!(state.as_deref(), Some("PENDING" | "EXPECTED"))
        {
            has_pending = true;
        } else if matches!(
            conclusion.as_deref(),
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED")
        ) || matches!(state.as_deref(), Some("SUCCESS"))
        {
            has_passing = true;
        }
    }
    if has_pending {
        Some("pending".into())
    } else if has_passing {
        Some("passing".into())
    } else {
        None
    }
}

async fn read_pr_status_via_gh(
    gh_bin: &OsString,
    repository: &str,
    number: u64,
) -> Result<PullRequestStatus> {
    let qualified_repo = format!("github.com/{repository}");
    let mut cmd = tokio::process::Command::new(gh_bin);
    cmd.env_remove("GH_HOST")
        .args([
            "pr",
            "view",
            &number.to_string(),
            "--repo",
            &qualified_repo,
            "--json",
            "state,statusCheckRollup",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);

    let locale = active_locale();
    let output = tokio::time::timeout(GH_TIMEOUT, cmd.output())
        .await
        .map_err(|_| Error::Network(t(locale, "t3.gh_timeout").into()))?
        .map_err(|_| Error::NotConnected(t(locale, "t3.gh_unavailable").into()))?;
    if !output.status.success() {
        return Err(Error::Protocol(t(locale, "t3.gh_failed").into()));
    }
    parse_gh_pr_status(&output.stdout)
}

fn parse_pr_checks_summary(value: &Value) -> Option<String> {
    if let Some(checks) = value["checks"].as_object() {
        let failed = checks
            .get("failed")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if failed > 0 {
            return Some("failing".into());
        }
        let pending = checks.get("pending").and_then(Value::as_u64).unwrap_or(0);
        if pending > 0 {
            return Some("pending".into());
        }
        let passed = checks.get("passed").and_then(Value::as_u64).unwrap_or(0);
        if passed > 0 {
            return Some("passing".into());
        }
        return None;
    }
    text(&value["checksState"])
}

async fn read_pr_status_raw(
    client: &T3Client,
    repository: &str,
    number: u64,
) -> Result<PullRequestStatus> {
    let raw = client
        .call_mcp(
            "pull_request_read",
            json!({
                "repository": repository,
                "number": number,
            }),
            READ_TIMEOUT,
        )
        .await?;
    let result: Value = serde_json::from_str(&raw)
        .map_err(|_| Error::Protocol(t(active_locale(), "t3.pr_read_invalid_json").into()))?;
    if !result.is_object() {
        return Err(Error::Protocol(
            t(active_locale(), "t3.pr_read_invalid_json").into(),
        ));
    }
    let checks_incomplete = result["checks"]["incomplete"].as_bool() == Some(true)
        || result["incomplete"].as_bool() == Some(true);
    Ok(PullRequestStatus {
        state: text(&result["state"]),
        checks: parse_pr_checks_summary(&result),
        checks_incomplete,
    })
}

async fn list_open_threads_raw(server: &dyn ToolServer) -> Result<Vec<ListedThread>> {
    let mut threads: Vec<ListedThread> = Vec::new();
    let mut arguments = json!({
        "allProjects": true,
        "settled": false,
        "snoozed": false,
        "includeSubagents": false,
        "limit": PAGE,
    });
    for _ in 0..MAX_PAGES {
        let mut page = call_json(server, "t3_thread_list", arguments.clone(), READ_TIMEOUT).await?;
        for item in take_array(&mut page, "threads", "t3_thread_list")? {
            if let Some(thread) = listed_thread(&item)?
                && threads.iter().all(|t| t.thread_id != thread.thread_id)
            {
                threads.push(thread);
            }
        }
        match &page["nextCursor"] {
            Value::Null => break,
            cursor => arguments["cursor"] = cursor.clone(),
        }
    }
    Ok(threads)
}

async fn read_snippet_raw(
    server: &dyn ToolServer,
    thread_id: &str,
    max_chars: usize,
) -> Result<ThreadSnippet> {
    let address = ThreadAddress {
        environment: None,
        id: thread_id,
    };
    let arguments = json!({
        "view": "messages",
        "limit": 2,
        "maxCharsPerItem": max_chars,
        "runLimit": 1,
    });
    let (page, items) = read_items(server, address, arguments).await?;
    let thread = &page["thread"];
    let pending_count = thread["pendingRequestCount"].as_u64().unwrap_or(0);
    let waiting_for_input = thread["waitingForInput"].as_bool() == Some(true) || pending_count > 0;
    let pending_question = if pending_count > 0 {
        pending_text(server, address).await.ok()
    } else {
        None
    };
    let latest_run_status = page["recentRuns"]
        .as_array()
        .and_then(|runs| {
            runs.iter()
                .max_by_key(|run| run["ordinal"].as_u64().unwrap_or(0))
                .or_else(|| runs.first())
        })
        .and_then(|run| text(&run["status"]));
    let pull_requests = parse_pull_requests(thread);
    Ok(ThreadSnippet {
        status: text(&thread["status"]),
        updated_at: text(&thread["updatedAt"]),
        waiting_for_input,
        pending_question,
        latest_run_status,
        pull_requests,
        last_message_snippet: snippet_from_items(&items, max_chars),
    })
}

/// The required thread title; T3 Code replaces it with a generated one.
fn provisional_title(prompt: &str) -> String {
    let line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= 60 {
        line
    } else {
        line.chars().take(59).chain(['…']).collect()
    }
}

#[async_trait::async_trait]
impl T3 for T3Client {
    async fn connect(&self) -> Result<T3Info> {
        let (session, tools) = self.exchange(Operation::ListTools).await?;
        Ok(T3Info {
            endpoint: self.config.endpoint.clone(),
            server_name: session.server_name,
            server_version: session.server_version,
            protocol_version: session.protocol_version,
            tool_names: tools
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|tool| text(&tool["name"]))
                .collect(),
        })
    }

    async fn list_projects(&self) -> Result<Vec<ProjectRef>> {
        let mut projects: Vec<ProjectRef> = Vec::new();
        let mut arguments = json!({"limit": PAGE});
        for _ in 0..MAX_PAGES {
            let mut page =
                call_json(self, "t3_project_list", arguments.clone(), READ_TIMEOUT).await?;
            for item in take_array(&mut page, "projects", "t3_project_list")? {
                if !item["archivedAt"].is_null() || !item["deletedAt"].is_null() {
                    continue;
                }
                let id = text(&item["id"]).ok_or_else(|| {
                    Error::Protocol(t(active_locale(), "t3.error.project_missing_id").into())
                })?;
                // Pages can shift while they are read.
                if projects.iter().all(|p| p.id != id) {
                    projects.push(ProjectRef {
                        id,
                        name: text(&item["title"]).unwrap_or_default(),
                        path: text(&item["workspaceRoot"]),
                        updated_at: text(&item["updatedAt"]),
                    });
                }
            }
            match &page["nextCursor"] {
                Value::Null => return Ok(projects),
                cursor => arguments["cursor"] = cursor.clone(),
            }
        }
        Ok(projects)
    }

    async fn list_threads(&self, project_id: Option<&str>, limit: usize) -> Result<Vec<ThreadRef>> {
        let mut threads: Vec<ThreadRef> = Vec::new();
        if limit == 0 {
            return Ok(threads);
        }
        let mut arguments = json!({"includeSubagents": false, "limit": limit.min(PAGE)});
        match project_id {
            Some(id) => arguments["projectId"] = json!(id),
            None => arguments["allProjects"] = json!(true),
        }
        for _ in 0..MAX_PAGES {
            let mut page =
                call_json(self, "t3_thread_list", arguments.clone(), READ_TIMEOUT).await?;
            for item in take_array(&mut page, "threads", "t3_thread_list")? {
                let thread = thread_ref(&item)?;
                if threads.iter().all(|t| t.id != thread.id) {
                    threads.push(thread);
                }
            }
            match &page["nextCursor"] {
                cursor if !cursor.is_null() && threads.len() < limit => {
                    arguments["cursor"] = cursor.clone();
                }
                _ => break,
            }
        }
        threads.truncate(limit);
        Ok(threads)
    }

    async fn read_thread(&self, thread_id: &str) -> Result<ThreadDigest> {
        let address = ThreadAddress {
            environment: None,
            id: thread_id,
        };
        read_digest(self, address).await
    }

    async fn start_thread(&self, project_id: &str, prompt: &str) -> Result<ThreadRef> {
        let title = provisional_title(prompt);
        let result = call_json(
            self,
            "t3_thread_launch",
            json!({
                "projectId": project_id,
                "title": title,
                "generateTitle": true,
                "message": prompt,
                "clientRequestId": oauth::random_token()?,
            }),
            WRITE_TIMEOUT,
        )
        .await?;
        if result["runId"].is_null() {
            return Err(Error::Protocol(
                t(active_locale(), "t3.error.thread_first_turn_not_started").into(),
            ));
        }
        Ok(ThreadRef {
            title,
            ..thread_ref(&result)?
        })
    }

    async fn send_to_thread(&self, thread_id: &str, message: &str) -> Result<()> {
        let result = call_json(
            self,
            "t3_thread_send",
            json!({
                "threadId": thread_id,
                "message": message,
                "mode": "auto",
                "clientRequestId": oauth::random_token()?,
            }),
            WRITE_TIMEOUT,
        )
        .await?;
        if result["messageId"].is_string() {
            Ok(())
        } else {
            Err(Error::Protocol(
                t(active_locale(), "t3.error.message_not_confirmed").into(),
            ))
        }
    }
}

#[async_trait::async_trait]
impl IndexSource for T3Client {
    async fn projects(&self) -> Result<Vec<ProjectRef>> {
        T3::list_projects(self).await
    }

    async fn open_threads(&self) -> Result<Vec<ListedThread>> {
        list_open_threads_raw(self).await
    }

    async fn read_thread_snippet(
        &self,
        thread_id: &str,
        max_chars: usize,
    ) -> Result<ThreadSnippet> {
        read_snippet_raw(self, thread_id, max_chars).await
    }

    async fn read_pr_status(
        &self,
        host: Option<&str>,
        repository: &str,
        number: u64,
    ) -> Result<PullRequestStatus> {
        match read_pr_status_raw(self, repository, number).await {
            Ok(status) => Ok(status),
            Err(mcp_error) => {
                // Installed T3 Code Nightly requires a current thread for
                // `pull_request_read`, which OAuth clients like Yapper do not
                // have. Fall back to read-only `gh pr view` for GitHub PRs.
                if let Some(gh_bin) = &self.gh_bin
                    && is_github_host(host)
                    && is_valid_github_repo(repository)
                    && let Ok(status) = read_pr_status_via_gh(gh_bin, repository, number).await
                {
                    return Ok(status);
                }
                Err(mcp_error)
            }
        }
    }
}

#[cfg(test)]
mod tests;
