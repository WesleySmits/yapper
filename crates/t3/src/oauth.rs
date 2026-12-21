//! OAuth 2.1 for the MCP endpoint: discovery, dynamic client registration,
//! authorization code with PKCE over a loopback redirect, and revocation.

use crate::mcp::network_error;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use t3voice_core::{Error, Result, active_locale, t, tf};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use url::Url;

const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const CALLBACK_PATH: &str = "/oauth/callback";

/// The Keychain item, shared with the orchestrator's tooling. Deliberately not
/// `Debug`: it must not end up in a log line.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Credential {
    pub endpoint: String,
    pub access_token: String,
    pub token_type: String,
    pub client_id: String,
    pub scope: Option<String>,
    /// Unix seconds. Accepts a fractional number written by other tooling.
    pub expires_at: Option<f64>,
    pub refresh_token: Option<String>,
}

impl Credential {
    pub fn expired(&self) -> bool {
        self.expires_at.is_some_and(|at| at <= now() + 5.0)
    }

    pub fn to_json(&self) -> String {
        let mut value = serde_json::to_value(self).expect("credential is plain data");
        value["expires_at"] = json!(self.expires_at.map(|at| at as i64));
        value.to_string()
    }
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// What discovery found out about the endpoint's authorization server.
pub(crate) struct AuthServer {
    issuer: String,
    authorization_endpoint: Url,
    token_endpoint: Url,
    registration_endpoint: Option<Url>,
    revocation_endpoint: Option<Url>,
    iss_required: bool,
    resource: String,
    scopes: Vec<String>,
}

fn bad_metadata(what: &str) -> Error {
    Error::Protocol(tf(
        active_locale(),
        "t3.oauth.bad_metadata",
        &[("detail", what)],
    ))
}

/// Credentials may only travel over TLS or stay on this machine.
fn safe_url(text: &str) -> Option<Url> {
    let url = Url::parse(text).ok()?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    (url.scheme() == "https" || (url.scheme() == "http" && local)).then_some(url)
}

/// `/.well-known/<name>` with the path inserted (RFC 8414 / RFC 9728), then bare.
fn well_known(base: &Url, name: &str) -> Vec<Url> {
    let path = base.path().trim_end_matches('/');
    let mut urls = Vec::new();
    for suffix in [path, ""] {
        let mut url = base.clone();
        url.set_query(None);
        url.set_path(&format!("/.well-known/{name}{suffix}"));
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

async fn first_json(http: &reqwest::Client, urls: &[Url]) -> Result<Option<Value>> {
    for url in urls {
        let response = http
            .get(url.clone())
            .header("accept", "application/json")
            .timeout(HTTP_TIMEOUT)
            .send()
            .await
            .map_err(network_error)?;
        if response.status().is_success()
            && let Ok(value) =
                serde_json::from_slice::<Value>(&response.bytes().await.map_err(network_error)?)
        {
            return Ok(Some(value));
        }
    }
    Ok(None)
}

/// `resource_metadata="…"` from a `WWW-Authenticate` header.
fn metadata_url(header: &str) -> Option<Url> {
    let rest = header.split_once("resource_metadata=")?.1;
    let value = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split([',', ' ']).next()?,
    };
    Url::parse(value).ok()
}

pub(crate) async fn discover(http: &reqwest::Client, endpoint: &str) -> Result<AuthServer> {
    let locale = active_locale();
    let endpoint_url =
        safe_url(endpoint).ok_or_else(|| bad_metadata(t(locale, "t3.oauth.unsafe_endpoint")))?;
    let challenge = http
        .post(endpoint_url.clone())
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body("{}")
        .timeout(HTTP_TIMEOUT)
        .send()
        .await
        .map_err(network_error)?;
    let mut urls = well_known(&endpoint_url, "oauth-protected-resource");
    if let Some(url) = challenge
        .headers()
        .get("www-authenticate")
        .and_then(|v| v.to_str().ok())
        .and_then(metadata_url)
        .filter(|url| url.origin() == endpoint_url.origin())
    {
        urls.insert(0, url);
    }
    let resource = first_json(http, &urls)
        .await?
        .ok_or_else(|| bad_metadata(t(locale, "t3.oauth.no_resource_desc")))?;
    let resource_id = resource["resource"].as_str().unwrap_or_default();
    if resource_id.trim_end_matches('/') != endpoint.trim_end_matches('/') {
        return Err(bad_metadata(t(locale, "t3.oauth.wrong_resource")));
    }
    let issuer = resource["authorization_servers"][0]
        .as_str()
        .ok_or_else(|| bad_metadata(t(locale, "t3.oauth.no_auth_server")))?;
    let issuer_url =
        safe_url(issuer).ok_or_else(|| bad_metadata(t(locale, "t3.oauth.unsafe_auth_server")))?;

    let mut urls = well_known(&issuer_url, "oauth-authorization-server");
    urls.extend(well_known(&issuer_url, "openid-configuration"));
    let server = first_json(http, &urls)
        .await?
        .ok_or_else(|| bad_metadata(t(locale, "t3.oauth.no_server_desc")))?;
    if server["issuer"].as_str() != Some(issuer) {
        return Err(bad_metadata(t(locale, "t3.oauth.issuer_mismatch")));
    }
    let lists = |key: &str, wanted: &str| {
        server[key]
            .as_array()
            .is_some_and(|v| v.iter().any(|item| item == wanted))
    };
    if !lists("code_challenge_methods_supported", "S256") {
        return Err(bad_metadata(t(locale, "t3.oauth.pkce_missing")));
    }
    let optional = |key: &str| server[key].as_str().and_then(safe_url);
    let required = |key: &str| optional(key).ok_or_else(|| bad_metadata(key));
    Ok(AuthServer {
        authorization_endpoint: required("authorization_endpoint")?,
        token_endpoint: required("token_endpoint")?,
        registration_endpoint: optional("registration_endpoint"),
        revocation_endpoint: optional("revocation_endpoint"),
        iss_required: server["authorization_response_iss_parameter_supported"] == true,
        issuer: issuer.to_owned(),
        resource: resource_id.to_owned(),
        scopes: resource["scopes_supported"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect(),
    })
}

/// 256 random bits, base64url.
pub(crate) fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| Error::Other(t(active_locale(), "t3.oauth.no_random").into()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(crate) struct LoginRequest<'a> {
    pub endpoint: &'a str,
    pub client_name: &'a str,
    pub open_browser: bool,
    pub on_url: &'a (dyn Fn(&str) + Send + Sync),
    pub patience: Duration,
}

pub(crate) async fn login(http: &reqwest::Client, request: LoginRequest<'_>) -> Result<Credential> {
    let locale = active_locale();
    let server = discover(http, request.endpoint).await?;
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|_| Error::Other(t(locale, "t3.oauth.port_failed").into()))?;
    let port = listener
        .local_addr()
        .map_err(|_| Error::Other(t(locale, "t3.oauth.port_failed").into()))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");
    let client_id = register(http, &server, request.client_name, &redirect_uri).await?;

    let verifier = random_token()?;
    let state = random_token()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = server.authorization_endpoint.clone();
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", &server.resource);
        if !server.scopes.is_empty() {
            query.append_pair("scope", &server.scopes.join(" "));
        }
    }
    (request.on_url)(url.as_str());
    if request.open_browser {
        let opened = tokio::process::Command::new("/usr/bin/open")
            .arg(url.as_str())
            .status()
            .await;
        if !opened.is_ok_and(|status| status.success()) {
            return Err(Error::Other(t(locale, "t3.oauth.browser_failed").into()));
        }
    }

    let expected = Expected {
        state,
        issuer: server.issuer.clone(),
        iss_required: server.iss_required,
    };
    let code = tokio::time::timeout(request.patience, wait_for_code(listener, expected))
        .await
        .map_err(|_| Error::AuthRequired(t(locale, "t3.oauth.approval_timeout").into()))??;

    let token = token_request(
        http,
        &server,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect_uri),
            ("client_id", &client_id),
            ("code_verifier", &verifier),
            ("resource", &server.resource),
        ],
    )
    .await?;
    Ok(token.into_credential(request.endpoint, client_id, None))
}

async fn register(
    http: &reqwest::Client,
    server: &AuthServer,
    client_name: &str,
    redirect_uri: &str,
) -> Result<String> {
    let locale = active_locale();
    let url = server
        .registration_endpoint
        .clone()
        .ok_or_else(|| bad_metadata(t(locale, "t3.oauth.registration_unsupported")))?;
    let body = json!({
        "client_name": client_name,
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let response = http
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .timeout(HTTP_TIMEOUT)
        .body(body.to_string())
        .send()
        .await
        .map_err(network_error)?;
    if !response.status().is_success() {
        let status_s = response.status().as_u16().to_string();
        return Err(Error::Protocol(tf(
            locale,
            "t3.oauth.registration_refused",
            &[("status", &status_s)],
        )));
    }
    let bytes = response.bytes().await.map_err(network_error)?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v["client_id"].as_str().map(str::to_owned))
        .ok_or_else(|| Error::Protocol(t(locale, "t3.oauth.no_client_id").into()))
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: Option<f64>,
    scope: Option<String>,
    refresh_token: Option<String>,
}

impl TokenResponse {
    fn into_credential(
        self,
        endpoint: &str,
        client_id: String,
        old: Option<&Credential>,
    ) -> Credential {
        Credential {
            endpoint: endpoint.to_owned(),
            access_token: self.access_token,
            token_type: "Bearer".into(),
            client_id,
            scope: self.scope.or_else(|| old.and_then(|o| o.scope.clone())),
            expires_at: self.expires_in.map(|seconds| (now() + seconds).floor()),
            refresh_token: self
                .refresh_token
                .or_else(|| old.and_then(|o| o.refresh_token.clone())),
        }
    }
}

fn form(fields: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish()
}

async fn post_form(
    http: &reqwest::Client,
    url: &Url,
    fields: &[(&str, &str)],
) -> Result<reqwest::Response> {
    http.post(url.clone())
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .timeout(HTTP_TIMEOUT)
        .body(form(fields))
        .send()
        .await
        .map_err(network_error)
}

async fn token_request(
    http: &reqwest::Client,
    server: &AuthServer,
    fields: &[(&str, &str)],
) -> Result<TokenResponse> {
    let locale = active_locale();
    let response = post_form(http, &server.token_endpoint, fields).await?;
    let status = response.status();
    let bytes = response.bytes().await.map_err(network_error)?;
    if status.is_client_error() {
        return Err(Error::AuthRequired(
            t(locale, "t3.oauth.token_refused").into(),
        ));
    }
    if !status.is_success() {
        let status_s = status.as_u16().to_string();
        return Err(Error::Protocol(tf(
            locale,
            "t3.oauth.token_http",
            &[("status", &status_s)],
        )));
    }
    // The parse error could quote the body, so it is dropped.
    serde_json::from_slice::<TokenResponse>(&bytes)
        .ok()
        .filter(|t| !t.access_token.is_empty() && t.token_type.eq_ignore_ascii_case("bearer"))
        .ok_or_else(|| Error::Protocol(t(locale, "t3.oauth.token_unusable").into()))
}

/// A new credential when the server ever issued a refresh token, else `None`.
pub(crate) async fn refresh(
    http: &reqwest::Client,
    credential: &Credential,
) -> Result<Option<Credential>> {
    let Some(refresh_token) = &credential.refresh_token else {
        return Ok(None);
    };
    let server = discover(http, &credential.endpoint).await?;
    let token = token_request(
        http,
        &server,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &credential.client_id),
            ("resource", &server.resource),
        ],
    )
    .await?;
    let client_id = credential.client_id.clone();
    Ok(Some(token.into_credential(
        &credential.endpoint,
        client_id,
        Some(credential),
    )))
}

/// True when the server confirmed the revocation, false when it offers none.
pub(crate) async fn revoke(http: &reqwest::Client, credential: &Credential) -> Result<bool> {
    let server = discover(http, &credential.endpoint).await?;
    let Some(url) = &server.revocation_endpoint else {
        return Ok(false);
    };
    let mut tokens = vec![(credential.access_token.as_str(), "access_token")];
    if let Some(token) = &credential.refresh_token {
        tokens.push((token, "refresh_token"));
    }
    for (token, hint) in tokens {
        let fields = [
            ("token", token),
            ("token_type_hint", hint),
            ("client_id", &credential.client_id),
        ];
        let status = post_form(http, url, &fields).await?.status().as_u16();
        if !(200..300).contains(&status) {
            let status_s = status.to_string();
            return Err(Error::Protocol(tf(
                active_locale(),
                "t3.oauth.revoke_failed",
                &[("status", &status_s)],
            )));
        }
    }
    Ok(true)
}

// ------------------------------------------------------------ loopback listener

struct Expected {
    state: String,
    issuer: String,
    iss_required: bool,
}

impl Expected {
    fn code(&self, query: &HashMap<String, String>) -> Result<String> {
        let locale = active_locale();
        let rejected = |why_key: &'static str| {
            Error::AuthRequired(tf(
                locale,
                "t3.oauth.aborted",
                &[("detail", t(locale, why_key))],
            ))
        };
        if query.get("state") != Some(&self.state) {
            return Err(rejected("t3.oauth.state_mismatch"));
        }
        match query.get("iss") {
            Some(iss) if *iss != self.issuer => {
                return Err(rejected("t3.oauth.wrong_server"));
            }
            None if self.iss_required => {
                return Err(rejected("t3.oauth.missing_issuer"));
            }
            _ => {}
        }
        if let Some(error) = query.get("error") {
            return Err(rejected(if error == "access_denied" {
                "t3.oauth.access_denied"
            } else {
                "t3.oauth.server_error"
            }));
        }
        query
            .get("code")
            .filter(|code| !code.is_empty())
            .cloned()
            .ok_or_else(|| rejected("t3.oauth.missing_code"))
    }
}

/// Each connection gets its own task, because browsers open spare connections
/// that never send a request.
async fn wait_for_code(listener: TcpListener, expected: Expected) -> Result<String> {
    let expected = Arc::new(expected);
    let (sender, mut outcome) = mpsc::channel(1);
    loop {
        tokio::select! {
            Some(result) = outcome.recv() => return result,
            connection = listener.accept() => {
                if let Ok((stream, _)) = connection {
                    let (expected, sender) = (expected.clone(), sender.clone());
                    tokio::spawn(async move {
                        let answer = answer_redirect(stream, &expected);
                        if let Ok(Some(result)) =
                            tokio::time::timeout(Duration::from_secs(10), answer).await
                        {
                            let _ = sender.send(result).await;
                        }
                    });
                }
            }
        }
    }
}

/// Handles one request; `None` when it was not the redirect.
async fn answer_redirect(mut stream: TcpStream, expected: &Expected) -> Option<Result<String>> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 || head.len() > 16 * 1024 {
            return None;
        }
        head.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&head);
    let target = head.strip_prefix("GET ").and_then(|r| r.split(' ').next());
    let url = target.and_then(|t| Url::parse(&format!("http://127.0.0.1{t}")).ok());
    let locale = active_locale();
    let Some(url) = url.filter(|url| url.path() == CALLBACK_PATH) else {
        respond(
            &mut stream,
            "404 Not Found",
            t(locale, "t3.oauth.page_not_found"),
        )
        .await;
        return None;
    };
    let query = url.query_pairs().into_owned().collect();
    let result = expected.code(&query);
    let (status, text) = match &result {
        Ok(_) => ("200 OK", t(locale, "t3.oauth.page_approved")),
        Err(_) => ("400 Bad Request", t(locale, "t3.oauth.page_failed")),
    };
    respond(&mut stream, status, text).await;
    Some(result)
}

async fn respond(stream: &mut TcpStream, status: &str, text: &str) {
    let lang = active_locale().code();
    let page = format!(
        "<!doctype html><html lang=\"{lang}\"><meta charset=\"utf-8\"><title>Yapper</title>\
         <body style=\"font:17px system-ui;margin:20vh auto;max-width:30em;text-align:center\">{text}</body></html>"
    );
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/html; charset=utf-8\r\ncache-control: no-store\r\n\
         referrer-policy: no-referrer\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn redirect_must_carry_our_state_and_the_known_issuer() {
        let expected = Expected {
            state: "s".into(),
            issuer: "http://127.0.0.1:1".into(),
            iss_required: true,
        };
        let iss = ("iss", "http://127.0.0.1:1");
        assert_eq!(
            expected
                .code(&query(&[("state", "s"), iss, ("code", "c")]))
                .unwrap(),
            "c"
        );
        for bad in [
            query(&[("state", "x"), iss, ("code", "c")]),
            query(&[iss, ("code", "c")]),
            query(&[("state", "s"), ("iss", "http://evil"), ("code", "c")]),
            query(&[("state", "s"), ("code", "c")]),
            query(&[("state", "s"), iss, ("error", "access_denied")]),
            query(&[("state", "s"), iss]),
        ] {
            assert!(matches!(expected.code(&bad), Err(Error::AuthRequired(_))));
        }
    }

    #[test]
    fn metadata_locations() {
        let header = r#"Bearer error="x", resource_metadata="http://127.0.0.1:1/m", scope="a""#;
        assert_eq!(
            metadata_url(header).unwrap().as_str(),
            "http://127.0.0.1:1/m"
        );
        let urls = well_known(&Url::parse("http://h/mcp").unwrap(), "n");
        assert_eq!(urls[0].path(), "/.well-known/n/mcp");
        assert_eq!(urls[1].path(), "/.well-known/n");
        assert!(safe_url("http://example.com/mcp").is_none());
        assert!(safe_url("http://127.0.0.1:3773/mcp").is_some());
    }
}
