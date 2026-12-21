//! A small, read-only client for T3 Core's local API (`GET /v1/overview`).
//!
//! Loopback only, bearer credential with scope `read`, no redirects, no proxy,
//! short timeouts and a bounded body. Errors name a kind and at most Core's
//! `error.code` and HTTP status: never the credential, the URL query or a body.

use super::wire::{self, Overview, ParseError};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use t3voice_core::secrets::{KEY_T3_CORE_CLIENT, SecretStore};
use url::{Host, Url};

/// Core's default bind address (decision 0008: loopback, port 4317).
pub const DEFAULT_CORE_URL: &str = "http://127.0.0.1:4317";
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
pub const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(2);
/// The overview carries ids and short codes; 1 MiB leaves ample room.
pub const DEFAULT_MAX_BODY: usize = 1024 * 1024;
/// Only `error.code` is read from a refusal, so its body can stay small.
const MAX_ERROR_BODY: usize = 4 * 1024;

/// A validated `http://` loopback base URL with an explicit port.
#[derive(Clone, PartialEq, Eq)]
pub struct CoreBaseUrl {
    url: Url,
    /// `localhost` is pinned to 127.0.0.1 so name resolution cannot leave loopback.
    pinned: Option<SocketAddr>,
    /// `host:port` as Core's Host check expects it, port always included
    /// (`Url` and the HTTP client both drop a default `:80`), IPv6 in brackets.
    authority: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseUrlError {
    Invalid,
    NotHttp,
    NotLoopback,
    /// No port, or port 0.
    MissingPort,
    /// User info, a path other than `/`, a query or a fragment.
    Extra,
}

impl CoreBaseUrl {
    pub fn parse(raw: &str) -> Result<Self, BaseUrlError> {
        let url = Url::parse(raw.trim()).map_err(|_| BaseUrlError::Invalid)?;
        if url.scheme() != "http" {
            return Err(BaseUrlError::NotHttp);
        }
        // `Url` drops the scheme's default port (`:80`), so whether a port
        // was written is read from the input itself.
        let port = has_explicit_port(raw.trim())
            .then(|| url.port_or_known_default())
            .flatten()
            .filter(|port| *port != 0)
            .ok_or(BaseUrlError::MissingPort)?;
        if !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(BaseUrlError::Extra);
        }
        // `host_str` is lowercase and brackets an IPv6 address.
        let authority = format!("{}:{port}", url.host_str().unwrap_or_default());
        let pinned = match url.host() {
            Some(Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST => None,
            Some(Host::Ipv6(ip)) if ip.is_loopback() => None,
            Some(Host::Domain("localhost")) => {
                Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
            }
            _ => return Err(BaseUrlError::NotLoopback),
        };
        Ok(Self {
            url,
            pinned,
            authority,
        })
    }

    /// The Host header value sent to Core: `host:port`, port always written.
    pub(crate) fn authority(&self) -> &str {
        &self.authority
    }

    /// The fixed address `localhost` resolves to; `None` for an IP host.
    #[cfg(test)]
    pub(crate) fn pinned(&self) -> Option<SocketAddr> {
        self.pinned
    }
}

/// True when the authority of an already parsed `http` URL ends in `:` and
/// at least one digit. Anything unusual reads as "no port" and is refused.
fn has_explicit_port(raw: &str) -> bool {
    let Some((_scheme, rest)) = raw.split_once(':') else {
        return false;
    };
    let rest = rest.trim_start_matches(['/', '\\']);
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    host_port.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && !host_port.ends_with(']')
            && !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
    })
}

impl fmt::Debug for CoreBaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CoreBaseUrl({})", self.url)
    }
}

/// A Core client credential in Core's v1 shape,
/// `t3c.c-<16 lowercase hex>.<43 base64url characters>` (decision 0008).
/// Never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct CoreCredential(String);

impl CoreCredential {
    /// Accepts Core's credential shape only; Core decides whether it is valid.
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let mut parts = raw.split('.');
        let shaped = parts.next() == Some("t3c")
            && parts.next().is_some_and(is_client_id)
            && parts.next().is_some_and(is_secret)
            && parts.next().is_none();
        shaped.then(|| Self(raw.to_owned()))
    }
}

/// Core's client id: `^c-[0-9a-f]{16}$`.
fn is_client_id(part: &str) -> bool {
    part.strip_prefix("c-").is_some_and(|hex| {
        hex.len() == 16
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Core's secret: 32 random bytes as unpadded base64url, `^[A-Za-z0-9_-]{43}$`.
fn is_secret(part: &str) -> bool {
    part.len() == 43
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl fmt::Debug for CoreCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CoreCredential(<redacted>)")
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum CredentialLookup {
    Found(CoreCredential),
    /// Nothing stored (or not in the credential's shape).
    NotConfigured,
    /// The store could not be read.
    Unavailable,
}

/// Where the Core client credential comes from. May block (Keychain):
/// call it off the async executor.
pub trait CoreCredentialSource: Send + Sync {
    fn credential(&self) -> CredentialLookup;
}

/// Reads the credential from Voice's [`SecretStore`] under its own item,
/// [`KEY_T3_CORE_CLIENT`]. It never reads any other item.
pub struct StoredCoreCredential {
    store: Arc<dyn SecretStore>,
}

impl StoredCoreCredential {
    pub fn new(store: Arc<dyn SecretStore>) -> Self {
        Self { store }
    }
}

impl CoreCredentialSource for StoredCoreCredential {
    fn credential(&self) -> CredentialLookup {
        match self.store.get(KEY_T3_CORE_CLIENT) {
            Ok(Some(raw)) => CoreCredential::parse(&raw)
                .map_or(CredentialLookup::NotConfigured, CredentialLookup::Found),
            Ok(None) => CredentialLookup::NotConfigured,
            Err(_) => CredentialLookup::Unavailable,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CoreClientConfig {
    pub base: CoreBaseUrl,
    pub connect_timeout: Duration,
    pub total_timeout: Duration,
    pub max_body: usize,
}

impl CoreClientConfig {
    pub fn new(base: CoreBaseUrl) -> Self {
        Self {
            base,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            max_body: DEFAULT_MAX_BODY,
        }
    }
}

/// Which overview to ask for. Voice ranks every open thread, so the project
/// selection is always `all`; the machine is optional.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverviewQuery {
    pub environment_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreError {
    /// The client could not be built.
    Setup,
    /// The environment id is not in Core's id shape; nothing was sent.
    InvalidQuery,
    ConnectionRefused,
    Timeout,
    /// Any other transport failure.
    Unreachable,
    /// 401: no or unknown credential.
    Unauthenticated,
    /// 403: the credential lacks scope `read` (or another refusal by Core).
    Forbidden {
        code: Option<String>,
    },
    /// Any other non-200 answer.
    Status {
        status: u16,
        code: Option<String>,
    },
    /// The body passed the size limit; reading stopped there.
    TooLarge,
    Malformed,
    Inconsistent,
}

impl CoreError {
    /// A fixed, log-safe name for the kind of failure.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::InvalidQuery => "invalid-query",
            Self::ConnectionRefused => "connection-refused",
            Self::Timeout => "timeout",
            Self::Unreachable => "unreachable",
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden { .. } => "forbidden",
            Self::Status { .. } => "status",
            Self::TooLarge => "too-large",
            Self::Malformed => "malformed",
            Self::Inconsistent => "inconsistent",
        }
    }
}

impl From<ParseError> for CoreError {
    fn from(error: ParseError) -> Self {
        match error {
            ParseError::Malformed => Self::Malformed,
            ParseError::Inconsistent => Self::Inconsistent,
        }
    }
}

pub struct CoreClient {
    http: reqwest::Client,
    base: CoreBaseUrl,
    max_body: usize,
}

impl CoreClient {
    pub fn new(config: CoreClientConfig) -> Result<Self, CoreError> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(config.connect_timeout)
            .timeout(config.total_timeout)
            .pool_max_idle_per_host(0);
        if let Some(addr) = config.base.pinned {
            builder = builder.resolve("localhost", addr);
        }
        Ok(Self {
            http: builder.build().map_err(|_| CoreError::Setup)?,
            base: config.base,
            max_body: config.max_body,
        })
    }

    /// `GET /v1/overview?projects=all[&environmentId=…]`.
    pub async fn overview(
        &self,
        credential: &CoreCredential,
        query: &OverviewQuery,
    ) -> Result<Overview, CoreError> {
        let request = self.overview_request(credential, query)?;
        let body = self.read_response(request).await?;
        Ok(wire::parse_overview(&body)?)
    }

    pub(super) async fn digest_body(
        &self,
        credential: &CoreCredential,
        body: Vec<u8>,
        locale: t3voice_core::Locale,
    ) -> Result<Vec<u8>, CoreError> {
        let url = self
            .base
            .url
            .join("/v1/thread-digests")
            .map_err(|_| CoreError::Setup)?;
        let request = self.authorized(
            self.http
                .post(url)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT_LANGUAGE, locale.code())
                .body(body),
            credential,
        )?;
        self.read_response(request).await
    }

    async fn read_response(&self, request: reqwest::Request) -> Result<Vec<u8>, CoreError> {
        let mut response = self
            .http
            .execute(request)
            .await
            .map_err(|e| transport_error(&e))?;
        let status = response.status().as_u16();
        if status != 200 {
            let body = read_bounded(&mut response, MAX_ERROR_BODY).await.ok();
            let code = body.as_deref().and_then(wire::parse_error_code);
            return Err(match status {
                401 => CoreError::Unauthenticated,
                403 => CoreError::Forbidden { code },
                _ => CoreError::Status { status, code },
            });
        }
        read_bounded(&mut response, self.max_body).await
    }

    /// The overview request, built but not sent. The Host header is set
    /// explicitly: Core compares it exactly with `host:port`, and the client
    /// would leave out a default `:80`.
    pub(crate) fn overview_request(
        &self,
        credential: &CoreCredential,
        query: &OverviewQuery,
    ) -> Result<reqwest::Request, CoreError> {
        if query
            .environment_id
            .as_deref()
            .is_some_and(|id| !wire::is_core_id(id))
        {
            return Err(CoreError::InvalidQuery);
        }
        let mut url = self
            .base
            .url
            .join("/v1/overview")
            .map_err(|_| CoreError::Setup)?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("projects", "all");
            if let Some(id) = &query.environment_id {
                pairs.append_pair("environmentId", id);
            }
        }
        self.authorized(self.http.get(url), credential)
    }

    fn authorized(
        &self,
        builder: reqwest::RequestBuilder,
        credential: &CoreCredential,
    ) -> Result<reqwest::Request, CoreError> {
        let mut bearer =
            reqwest::header::HeaderValue::from_str(&format!("Bearer {}", credential.0))
                .map_err(|_| CoreError::Setup)?;
        bearer.set_sensitive(true);
        let host = reqwest::header::HeaderValue::from_str(self.base.authority())
            .map_err(|_| CoreError::Setup)?;
        builder
            .header(reqwest::header::HOST, host)
            .header(reqwest::header::AUTHORIZATION, bearer)
            .header(reqwest::header::ACCEPT, "application/json")
            .build()
            .map_err(|_| CoreError::Setup)
    }
}

async fn read_bounded(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, CoreError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(CoreError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| transport_error(&e))? {
        if body.len() + chunk.len() > limit {
            return Err(CoreError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn transport_error(error: &reqwest::Error) -> CoreError {
    if error.is_timeout() {
        return CoreError::Timeout;
    }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::ConnectionRefused => return CoreError::ConnectionRefused,
                std::io::ErrorKind::TimedOut => return CoreError::Timeout,
                _ => {}
            }
        }
        source = cause.source();
    }
    CoreError::Unreachable
}
