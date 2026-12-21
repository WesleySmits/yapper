//! [`T3Host`]: offers T3 Code's tools to the delegated model and executes the
//! calls it chooses to make.

use crate::client::{T3Client, ThreadAddress, read_digest};
use crate::follow::{Follows, follow};
use crate::index::{IndexStore, PriorityTier, PullRequestStatus, TriageFilter};
use crate::mcp::{READ_TIMEOUT, WAIT_TIMEOUT, WRITE_TIMEOUT};
use crate::speech;
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use t3voice_core::redact::redact_text;
use t3voice_core::{
    Answer, Decider, Error, Fragment, Locale, Question, Result, Speaker, ToolCall, ToolHost,
    ToolSpec, UpdateSink, active_locale, logln, t, tf,
};

/// These need file bytes, which a voice call cannot supply.
const EXCLUDED: [&str; 3] = [
    "t3_attachment_prepare_upload",
    "t3_attachment_discard",
    "t3_thread_send_attachments",
];

/// Name of the local, read-only virtual tool backed by the cached thread index.
pub const TRIAGE_TOOL: &str = "t3_triage";

/// Curated core set of T3 Code tools offered to the voice backend by default.
/// Keeping the offered catalogue focused lowers prompt size and latency.
/// Set `HostPolicy::all_tools` (`T3VOICE_ALL_TOOLS=1`) to expose all
/// non-excluded MCP tools instead.
pub const VOICE_TOOLS: [&str; 21] = [
    // Projecten
    "t3_project_list",
    "t3_project_read",
    // Threads
    "t3_thread_list",
    "t3_thread_read",
    "t3_thread_search",
    "t3_thread_launch",
    "t3_thread_send",
    "t3_thread_interrupt",
    "t3_thread_force_stop",
    "t3_thread_organize",
    "t3_thread_update",
    "t3_pending_request",
    // Pull requests & CI
    "pull_request_list",
    "pull_request_read",
    "pull_request_review",
    "pull_request_merge",
    "ci_logs",
    "ci_rerun",
    // Issues & omgevingen
    "list_issues",
    "read_issue",
    "t3_environment_links",
];

/// Tools that are hard to undo, with their localized action description keys.
/// They only run after the owner confirmed the action aloud.
const CONFIRMED: [(&str, &str); 6] = [
    ("t3_project_delete", "host.confirm.action.project_delete"),
    ("pull_request_merge", "host.confirm.action.pr_merge"),
    ("t3_thread_force_stop", "host.confirm.action.force_stop"),
    ("t3_environment_unlink", "host.confirm.action.env_unlink"),
    (
        "delete_scheduled_task",
        "host.confirm.action.delete_scheduled",
    ),
    ("t3_mcp_server_update", "host.confirm.action.mcp_update"),
];
const MIN_CONFIRMATION: f64 = 0.8;

const RESULT_LIMIT: usize = 20_000;
/// How much of the conversation the confirmation check sees.
const TRANSCRIPT_LIMIT: usize = 4_000;
const ARGUMENTS_LIMIT: usize = 2_000;
const SUMMARY_LIMIT: usize = 300;
const TITLE_LIMIT: usize = 60;
/// A message is not held up longer than this to look up the previous answer.
const BASELINE_PATIENCE: Duration = Duration::from_secs(5);

/// T3 Code's MCP tools without interpretation, so that tests can replace them.
#[async_trait]
pub(crate) trait ToolServer: Send + Sync {
    /// Every tool the server has. Connects if needed.
    async fn catalogue(&self) -> Result<Vec<Tool>>;
    /// The complete result text. A result the server marks as an error is an
    /// [`Error::Protocol`] with its message.
    async fn call(&self, tool: &str, arguments: Value, timeout: Duration) -> Result<String>;
    /// Optional read-only GitHub PR check lookup used only after `T3Host` has
    /// verified that the requested PR belongs to `github.com`.
    async fn read_github_pr_checks(
        &self,
        _repository: &str,
        _number: u64,
    ) -> Result<PullRequestStatus> {
        Err(Error::Protocol(
            t(active_locale(), "host.gh_fallback_unavailable").into(),
        ))
    }
}

/// One entry of `tools/list`.
#[derive(Clone, Debug)]
pub(crate) struct Tool {
    name: String,
    title: Option<String>,
    description: String,
    parameters: Value,
    read_only: bool,
}

impl Tool {
    pub fn parse(tool: &Value) -> Option<Self> {
        let name = tool["name"].as_str()?.to_owned();
        let title = tool["title"]
            .as_str()
            .or(tool["annotations"]["title"].as_str())
            .filter(|title| !title.trim().is_empty())
            .map(str::to_owned);
        let mut parameters = tool["inputSchema"].clone();
        if parameters["type"].is_null() {
            parameters = json!({"type": "object", "properties": {}});
        } else if parameters["type"] == "object" && parameters["properties"].is_null() {
            // Function tools need the key, also when there are no arguments.
            parameters["properties"] = json!({});
        }
        Some(Self {
            description: tool["description"]
                .as_str()
                .or(title.as_deref())
                .unwrap_or(&name)
                .to_owned(),
            // Reading a thread is not marked read-only because it marks the
            // final result of a delegated child thread as delivered.
            read_only: tool["annotations"]["readOnlyHint"] == true || name == "t3_thread_read",
            name,
            title,
            parameters,
        })
    }

    fn label(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.name)
    }

    fn status_line(&self) -> String {
        let label = speech::shorten(self.label(), TITLE_LIMIT).0;
        let mut rest = label.chars();
        let start = rest.next().into_iter().flat_map(char::to_lowercase);
        format!("T3 Code: {}{}", start.collect::<String>(), rest.as_str())
    }

    fn timeout(&self) -> Duration {
        match (self.name.as_str(), self.read_only) {
            ("t3_thread_wait", _) => WAIT_TIMEOUT,
            (_, true) => READ_TIMEOUT,
            (_, false) => WRITE_TIMEOUT,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostPolicy {
    /// Proefstand: tools that change anything are not executed.
    pub dry_run: bool,
    /// When false (the default), only [`VOICE_TOOLS`] are offered to the model.
    /// When true (`T3VOICE_ALL_TOOLS=1`), all non-excluded MCP tools are offered.
    pub all_tools: bool,
}

impl HostPolicy {
    /// Whether this policy offers the MCP tool `name` to the backend model.
    pub fn is_offered(self, name: &str) -> bool {
        !EXCLUDED.contains(&name) && (self.all_tools || VOICE_TOOLS.contains(&name))
    }
}

/// Live resolver returning `(focus_projects, summarizer_context)` from a single
/// consistent memory snapshot whenever `t3_triage` runs.
pub type TriageContextResolver = Arc<dyn Fn() -> (Vec<String>, Option<String>) + Send + Sync>;

/// Called after a tool that can change T3 Code state ran successfully. Must
/// return at once: it runs on the tool path of a live call.
pub type MutationHook = Arc<dyn Fn() + Send + Sync>;

/// Executes the delegated model's function calls on the local T3 Code.
pub struct T3Host {
    server: Arc<dyn ToolServer>,
    decider: Arc<dyn Decider>,
    policy: HostPolicy,
    status: Box<dyn Fn(String) + Send + Sync>,
    /// What was last offered to the model; only these tools can be called.
    offered: Mutex<Option<Arc<Vec<Tool>>>>,
    follows: Arc<Follows>,
    /// Optional local thread index store backing the virtual `t3_triage` tool.
    index_store: Option<IndexStore>,
    /// Static fallback focus project names/IDs used to rank threads in `t3_triage`.
    focus_projects: Vec<String>,
    /// Live resolver for `(focus_projects, summarizer_context)` so mid-call
    /// memory updates keep focus ranking and card-context invalidation aligned.
    triage_context: Option<TriageContextResolver>,
    /// Optional observer of successful changing tool calls (shadow comparison).
    mutation_hook: Option<MutationHook>,
    /// Active locale for tool descriptions, confirmation prompts, triage, and follow-ups.
    locale: Locale,
}

/// The text for the model, and how the call ended for the log.
struct Outcome {
    log: &'static str,
    text: String,
}

impl Outcome {
    fn refused(text: String) -> Self {
        Self {
            log: "niet uitgevoerd",
            text,
        }
    }
}

impl T3Host {
    /// `status` receives a short Dutch line for the window while a tool runs,
    /// e.g. "T3 Code: threads opvragen".
    pub fn new(
        t3: Arc<T3Client>,
        decider: Arc<dyn Decider>,
        policy: HostPolicy,
        status: impl Fn(String) + Send + Sync + 'static,
    ) -> Self {
        Self::with_server(t3, decider, policy, status)
    }

    /// Attaches the local thread index store and focus projects used by the
    /// virtual read-only `t3_triage` tool.
    pub fn with_index(mut self, store: Option<IndexStore>, focus_projects: Vec<String>) -> Self {
        self.index_store = store;
        self.focus_projects = focus_projects;
        self
    }

    /// Sets a live resolver returning `(focus_projects, summarizer_context)`
    /// atomically from the latest memory snapshot on each `t3_triage` call.
    pub fn with_triage_context_resolver(mut self, resolver: TriageContextResolver) -> Self {
        self.triage_context = Some(resolver);
        self
    }

    /// Sets an observer that is told, without any detail, that a changing tool
    /// ran successfully. Not called for refused, dry-run or failed calls.
    pub fn with_mutation_hook(mut self, hook: MutationHook) -> Self {
        self.mutation_hook = Some(hook);
        self
    }

    /// Sets the locale used for tool descriptions, confirmation prompts, triage
    /// output, and spoken thread follow-ups.
    pub fn with_locale(mut self, locale: Locale) -> Self {
        self.locale = locale;
        self
    }

    fn with_server(
        server: Arc<dyn ToolServer>,
        decider: Arc<dyn Decider>,
        policy: HostPolicy,
        status: impl Fn(String) + Send + Sync + 'static,
    ) -> Self {
        Self {
            server,
            decider,
            policy,
            status: Box::new(status),
            offered: Mutex::default(),
            follows: Arc::default(),
            index_store: None,
            focus_projects: Vec::new(),
            triage_context: None,
            mutation_hook: None,
            locale: active_locale(),
        }
    }

    /// Connects if needed and returns the tools to offer the model.
    pub async fn tool_specs(&self) -> Result<Vec<ToolSpec>> {
        Ok(self
            .load()
            .await?
            .iter()
            .map(|tool| ToolSpec {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
            })
            .collect())
    }

    async fn load(&self) -> Result<Arc<Vec<Tool>>> {
        let mut tools: Vec<Tool> = vec![triage_tool(self.locale)];
        for tool in self.server.catalogue().await? {
            // Pages can shift while they are read.
            let known = tools.iter().any(|t| t.name == tool.name);
            if !known && self.policy.is_offered(&tool.name) {
                tools.push(tool);
            }
        }
        let tools = Arc::new(tools);
        *self.offered.lock().unwrap_or_else(PoisonError::into_inner) = Some(tools.clone());
        Ok(tools)
    }

    async fn find(&self, name: &str) -> Result<Option<Tool>> {
        if name == TRIAGE_TOOL {
            return Ok(Some(triage_tool(self.locale)));
        }
        let offered = self
            .offered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let tools = match offered {
            Some(tools) => tools,
            None => self.load().await?,
        };
        Ok(tools.iter().find(|tool| tool.name == name).cloned())
    }

    async fn run(&self, tool: &Tool, call: &ToolCall, sink: Arc<dyn UpdateSink>) -> Outcome {
        let locale = self.locale;
        let name = &tool.name;
        let Some(arguments) = parse_arguments(&call.arguments) else {
            return Outcome::refused(tf(
                locale,
                "host.refused.invalid_args",
                &[("marker", t(locale, "host.marker.error")), ("tool", name)],
            ));
        };
        if trace_arguments() {
            logln!("tool {name}: argumenten {}", traced_arguments(&arguments));
        }
        let summary = speech::shorten(&compact(&arguments), SUMMARY_LIMIT).0;
        // Confirmation comes first, so that the proefstand rehearses the real order.
        if let Some((_, action_key)) = CONFIRMED.iter().find(|(tool, _)| tool == name) {
            let action = t(locale, action_key);
            if let Err(why_key) = self.confirmed(tool, action, &arguments, call).await {
                return Outcome::refused(tf(
                    locale,
                    "host.refused.confirmation",
                    &[
                        ("marker", t(locale, "host.marker.confirm")),
                        ("tool", name),
                        ("why", t(locale, why_key)),
                        ("action", action),
                        ("summary", &summary),
                    ],
                ));
            }
        }
        if self.policy.dry_run && !tool.read_only {
            return Outcome::refused(tf(
                locale,
                "host.refused.dry_run",
                &[
                    ("marker", t(locale, "host.marker.dry_run")),
                    ("tool", name),
                    ("summary", &summary),
                ],
            ));
        }
        self.execute(tool, arguments, sink).await
    }

    async fn execute(
        &self,
        tool: &Tool,
        arguments: Map<String, Value>,
        sink: Arc<dyn UpdateSink>,
    ) -> Outcome {
        if tool.name == TRIAGE_TOOL {
            return self.execute_triage(&arguments).await;
        }
        let field = |key: &str| {
            arguments
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let (environment, addressed) = (field("environmentId"), field("threadId"));
        let before = match &addressed {
            Some(id) if tool.name == "t3_thread_send" => {
                self.latest_answer(environment.as_deref(), id).await
            }
            _ => None,
        };
        let pr_fallback = (tool.name == "pull_request_read")
            .then(|| pr_read_checks_args(&arguments))
            .flatten();
        let result = self
            .server
            .call(&tool.name, Value::Object(arguments), tool.timeout())
            .await;
        let text = match result {
            Ok(text) => text,
            Err(error) => {
                if let Some((repository, number, requested_checks_detail)) = pr_fallback
                    && is_requires_current_thread(&error)
                    && self.is_verified_github_pr(&repository, number).await
                    && let Ok(status) = self.server.read_github_pr_checks(&repository, number).await
                {
                    let mut payload = json!({
                        "repository": repository,
                        "number": number,
                        "state": status.state,
                        "checksState": status.checks,
                        "source": "gh_fallback",
                    });
                    if requested_checks_detail {
                        payload["partial"] = json!(true);
                        payload["checksDetailOmitted"] = json!(true);
                        payload["note"] = json!(t(self.locale, "host.gh_fallback_note"));
                    }
                    return Outcome {
                        log: "uitgevoerd",
                        text: payload.to_string(),
                    };
                }
                return Outcome {
                    log: "mislukt",
                    text: error_text(self.locale, tool, &error),
                };
            }
        };
        // `t3_thread_read` is only marked as changing because it marks a
        // delegated result as delivered; it does not change any ranking.
        if !tool.read_only
            && tool.name != "t3_thread_read"
            && let Some(hook) = &self.mutation_hook
        {
            hook();
        }
        if let Some(thread_id) = thread_to_follow(&tool.name, &text, addressed) {
            let (server, follows) = (self.server.clone(), self.follows.clone());
            follow(
                server,
                follows,
                self.locale,
                environment,
                thread_id,
                before,
                sink,
            );
        }
        Outcome {
            log: "uitgevoerd",
            text: bounded(self.locale, slim(&tool.name, text)),
        }
    }

    async fn execute_triage(&self, arguments: &Map<String, Value>) -> Outcome {
        let locale = self.locale;
        let filter = match parse_triage_filter(locale, arguments) {
            Ok(filter) => filter,
            Err(reason) => {
                return Outcome::refused(format!("{}: {reason}", t(locale, "host.marker.error")));
            }
        };
        let Some(store) = self.index_store.clone() else {
            return Outcome {
                log: "uitgevoerd",
                text: t(locale, "host.triage.unavailable").into(),
            };
        };
        let mut index = tokio::task::spawn_blocking(move || store.load())
            .await
            .unwrap_or_default();
        let (focus_projects, expected_context) = match &self.triage_context {
            Some(resolver) => resolver(),
            None => (self.focus_projects.clone(), None),
        };
        index.expire_cards_for_context(expected_context.as_deref());
        let text = index.format_triage_for_locale(&filter, &focus_projects, locale);
        Outcome {
            log: "uitgevoerd",
            text: bounded(self.locale, text),
        }
    }

    async fn is_verified_github_pr(&self, repository: &str, number: u64) -> bool {
        let Some(store) = self.index_store.clone() else {
            return false;
        };
        let repo = repository.to_owned();
        tokio::task::spawn_blocking(move || store.load().is_verified_github_pr(&repo, number))
            .await
            .unwrap_or(false)
    }

    /// The thread's newest answer before a message is sent to it.
    async fn latest_answer(&self, environment: Option<&str>, id: &str) -> Option<String> {
        let address = ThreadAddress { environment, id };
        tokio::time::timeout(
            BASELINE_PATIENCE,
            read_digest(self.server.as_ref(), address),
        )
        .await
        .ok()?
        .ok()?
        .latest_assistant_text
    }

    /// Whether the owner just confirmed this action; otherwise why that is unknown.
    async fn confirmed(
        &self,
        tool: &Tool,
        action: &str,
        arguments: &Map<String, Value>,
        call: &ToolCall,
    ) -> Result<(), &'static str> {
        let locale = self.locale;
        let transcript = recent_transcript(locale, &call.transcript);
        let short_args = speech::shorten(&compact(arguments), ARGUMENTS_LIMIT).0;
        let evidence = tf(
            locale,
            "host.confirm.evidence",
            &[
                ("transcript", &transcript),
                ("tool", tool.label()),
                ("action", action),
                ("arguments", &short_args),
            ],
        );
        let question = Question::Predicate {
            name: "actie_bevestigd".into(),
            instructions: tf(
                locale,
                "host.confirm.instructions",
                &[("speaker_user", t(locale, "host.confirm.speaker_user"))],
            ),
        };
        match self.decider.decide(&evidence, &[question]).await.as_deref() {
            Ok([Answer::Predicate { probability, .. }]) if *probability >= MIN_CONFIRMATION => {
                Ok(())
            }
            Ok([Answer::Predicate { .. }]) => Err("host.confirm.not_confirmed"),
            _ => Err("host.confirm.check_failed"),
        }
    }
}

#[async_trait]
impl ToolHost for T3Host {
    async fn call(&self, call: ToolCall, sink: Arc<dyn UpdateSink>) -> String {
        let locale = self.locale;
        let error_marker = t(locale, "host.marker.error");
        let started = Instant::now();
        let (name, outcome) = match self.find(&call.name).await {
            Ok(Some(tool)) => {
                (self.status)(tool.status_line());
                let outcome = self.run(&tool, &call, sink).await;
                (tool.name, outcome)
            }
            // The name is the model's own text, so it stays out of the log.
            Ok(None) => {
                let short_name = speech::shorten(&call.name, 80).0;
                (
                    "(onbekend)".into(),
                    Outcome::refused(tf(
                        locale,
                        "host.refused.unknown_tool",
                        &[("marker", error_marker), ("tool", &short_name)],
                    )),
                )
            }
            Err(error) => (
                "tools/list".into(),
                Outcome::refused(format!("{error_marker}: {}", message(locale, &error))),
            ),
        };
        let elapsed = started.elapsed().as_millis();
        // A failure is logged with the server's own (token-free) reason, so a
        // recurring wrong call can be traced. Results are never logged.
        let prefix = format!("{error_marker}: ");
        let reason = match outcome.text.strip_prefix(&prefix) {
            Some(reason) => format!(" · {}", redact_text(&speech::shorten(reason, 160).0)),
            None => String::new(),
        };
        logln!("tool {name}: {} in {elapsed} ms{reason}", outcome.log);
        outcome.text
    }
}

fn triage_tool(locale: Locale) -> Tool {
    Tool {
        name: TRIAGE_TOOL.into(),
        title: Some(t(locale, "host.triage.title").into()),
        description: t(locale, "host.triage.description").into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "projectId": {
                    "type": "string",
                    "description": t(locale, "host.triage.param_project")
                },
                "category": {
                    "type": "string",
                    "enum": ["waiting", "blocked", "review", "focus", "other"],
                    "description": t(locale, "host.triage.param_category")
                },
                "query": {
                    "type": "string",
                    "description": t(locale, "host.triage.param_query")
                },
                "limit": {
                    "type": "integer",
                    "minimum": 1,
                    "description": t(locale, "host.triage.param_limit")
                }
            },
            "additionalProperties": false
        }),
        read_only: true,
    }
}

fn parse_triage_filter(
    locale: Locale,
    arguments: &Map<String, Value>,
) -> std::result::Result<TriageFilter, String> {
    let string_arg = |key: &str| -> std::result::Result<Option<String>, String> {
        match arguments.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => {
                let trimmed = value.trim();
                Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
            }
            Some(_) => Err(tf(locale, "host.triage.err_string", &[("key", key)])),
        }
    };

    let project_id = string_arg("projectId")?;
    let tier = match string_arg("category")? {
        None => None,
        Some(raw) => match PriorityTier::parse_category(&raw) {
            Some(tier) => Some(tier),
            None => {
                // Never echo the submitted value: error lines are logged by default.
                return Err(t(locale, "host.triage.err_category").into());
            }
        },
    };
    let query = string_arg("query")?;
    let limit = match arguments.get("limit") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) if n >= 1 => Some(n),
            _ => return Err(t(locale, "host.triage.err_limit").into()),
        },
    };

    Ok(TriageFilter {
        project_id,
        tier,
        query,
        limit,
    })
}

fn is_requires_current_thread(error: &Error) -> bool {
    matches!(
        error,
        Error::Protocol(message) if message.to_ascii_lowercase().contains("requires a current thread")
    )
}

fn pr_read_checks_args(arguments: &Map<String, Value>) -> Option<(String, u64, bool)> {
    let repository = arguments.get("repository")?.as_str()?.trim();
    if repository.is_empty() {
        return None;
    }
    let number = arguments.get("number")?.as_u64().filter(|n| *n >= 1)?;
    // Never intercept cursor-paginated, review-thread, or remote-environment requests.
    if arguments.contains_key("cursor")
        || arguments.contains_key("includeResolved")
        || arguments.contains_key("environmentId")
    {
        return None;
    }
    let requested_checks_detail = match arguments.get("include") {
        None => false,
        Some(Value::Array(items)) if items.len() == 1 && items[0].as_str() == Some("checks") => {
            true
        }
        Some(_) => return None,
    };
    Some((repository.to_owned(), number, requested_checks_detail))
}

fn parse_arguments(text: &str) -> Option<Map<String, Value>> {
    if text.trim().is_empty() {
        return Some(Map::new());
    }
    serde_json::from_str(text).ok()
}

/// Logged once when argument tracing is switched on; it shows no values.
const TRACE_ARGS_WARNING: &str = "LET OP: T3VOICE_TRACE_ARGS=1 staat aan. Toolargumenten, \
     waaronder wat de gebruiker zei, komen ingekort en zonder herkende geheimen in het log. \
     Zet de variabele uit en ruim het log op na de controle.";

/// Arguments can hold what the owner said, so they are only logged on request,
/// for a check: exactly `T3VOICE_TRACE_ARGS=1`. Read once.
fn trace_arguments() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = trace_arguments_from(std::env::var_os("T3VOICE_TRACE_ARGS").as_deref());
        if on {
            logln!("{TRACE_ARGS_WARNING}");
        }
        on
    })
}

fn trace_arguments_from(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|value| value == "1")
}

/// Redacted before shortening, so that no secret is cut beyond recognition.
fn traced_arguments(arguments: &Map<String, Value>) -> String {
    speech::shorten(&redact_text(&compact(arguments)), 300).0
}

fn compact(arguments: &Map<String, Value>) -> String {
    serde_json::to_string(arguments).unwrap_or_default()
}

/// The error without the prefix that is meant for the window.
fn message(locale: Locale, error: &Error) -> String {
    match error {
        Error::Protocol(why) | Error::Other(why) => why.clone(),
        other => other.display_for(locale),
    }
}

fn error_text(locale: Locale, tool: &Tool, error: &Error) -> String {
    let mut text = format!(
        "{}: {}",
        t(locale, "host.marker.error"),
        message(locale, error)
    );
    // After a lost answer the change may still have happened.
    if !tool.read_only && matches!(error, Error::Network(_)) {
        text += t(locale, "host.error.write_uncertain");
    }
    text
}

/// The thread whose agent starts working because of this call.
fn thread_to_follow(tool: &str, result: &str, addressed: Option<String>) -> Option<String> {
    if !matches!(tool, "t3_thread_launch" | "t3_thread_send") {
        return None;
    }
    let result: Value = serde_json::from_str(result).unwrap_or_default();
    // A launch without a message creates a thread in which nothing runs.
    let field = |key: &str| result.get(key);
    if field("runId") == Some(&Value::Null) && field("status") == Some(&Value::Null) {
        return None;
    }
    result["threadId"].as_str().map(str::to_owned).or(addressed)
}

/// A list result without the fields nobody asks about in a call. Every token
/// the model has to read delays the spoken answer. Fields are dropped by name,
/// so ids, totals, cursors and anything T3 Code adds later stay;
/// `t3_project_read` and `t3_thread_read` still give the full record.
fn slim(tool: &str, text: String) -> String {
    let (rows, dropped): (&str, &[&str]) = match tool {
        "t3_project_list" => (
            "projects",
            &[
                "autoPull",
                "defaultModelSelection",
                "defaultThreadEnvMode",
                "faviconPath",
                "projectIcon",
                "scripts",
                "trackedFolders",
            ],
        ),
        "t3_thread_list" => (
            "threads",
            &[
                "createdBy",
                "creationSource",
                "interactionMode",
                "itemCount",
                "link",
                "runtimeMode",
            ],
        ),
        "t3_thread_search" => ("matches", &["link"]),
        _ => return text,
    };
    let Ok(Value::Object(mut page)) = serde_json::from_str(&text) else {
        return text;
    };
    let Some(Value::Array(mut items)) = page.remove(rows) else {
        return text;
    };
    for item in items.iter_mut().filter_map(Value::as_object_mut) {
        item.retain(|key, value| {
            let empty = value.is_null() || value.as_array().is_some_and(Vec::is_empty);
            !empty && !dropped.contains(&key.as_str())
        });
        if let Some(repository) = item.remove("repositoryIdentity") {
            let name = ["displayName", "canonicalKey"]
                .iter()
                .find_map(|key| repository[key].as_str());
            item.insert("repository".into(), json!(name));
        }
        let pull_requests = item.get_mut("pullRequests").and_then(Value::as_array_mut);
        for pull_request in pull_requests.into_iter().flatten() {
            if let Some(fields) = pull_request.as_object_mut() {
                fields.retain(|key, _| matches!(key.as_str(), "repository" | "number" | "state"));
            }
        }
    }
    // The total and the cursor go first, so that they survive when a long
    // result is cut off.
    let items = Value::Array(items);
    if page.is_empty() {
        return json!({ rows: items }).to_string();
    }
    let mut result = Value::Object(page).to_string();
    result.pop();
    result += &format!(",\"{rows}\":{items}}}");
    result
}

/// The result as the model gets it: never empty and of limited length.
fn bounded(locale: Locale, text: String) -> String {
    if text.trim().is_empty() {
        return t(locale, "host.output.empty").into();
    }
    let Some((end, _)) = text.char_indices().nth(RESULT_LIMIT) else {
        return text;
    };
    let dropped = text[end..].chars().count().to_string();
    format!(
        "{}\n{}",
        &text[..end],
        tf(locale, "host.output.truncated", &[("dropped", &dropped)])
    )
}

/// The end of the conversation, one labelled line per turn, newest last.
fn recent_transcript(locale: Locale, fragments: &[Fragment]) -> String {
    let mut turns: Vec<(Speaker, String)> = Vec::new();
    for fragment in fragments {
        match turns.last_mut() {
            Some((speaker, text)) if *speaker == fragment.speaker => text.push_str(&fragment.text),
            _ => turns.push((fragment.speaker, fragment.text.clone())),
        }
    }
    let user_label = t(locale, "host.confirm.speaker_user");
    let assistant_label = t(locale, "host.confirm.speaker_assistant");
    let mut lines = Vec::new();
    let mut room = TRANSCRIPT_LIMIT;
    for (speaker, text) in turns.iter().rev() {
        // One line per turn: spoken text can never pose as another speaker.
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let length = text.chars().count();
        if length == 0 {
            continue;
        }
        let tail: String = text.chars().skip(length.saturating_sub(room)).collect();
        let label = match speaker {
            Speaker::User => user_label,
            Speaker::Assistant => assistant_label,
        };
        lines.push(format!("{label}: {tail}"));
        room = room.saturating_sub(length);
        if room == 0 {
            break;
        }
    }
    lines.reverse();
    lines.join("\n")
}

#[cfg(test)]
mod tests;
