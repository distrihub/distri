//! Outbound requests to a URL a user, a workspace or an agent chose go only to
//! public addresses.
//!
//! [`Guard::client`] (or [`Guard::client_builder`]) makes a [`GuardedClient`]:
//! - every request's URL is checked before it is sent (scheme `http`/`https`,
//!   IP literals, which never reach a resolver, and internal host names); its
//!   only send path is [`GuardedRequest::send`];
//! - a host is looked up once, refused when any of its addresses is not public,
//!   and the connection goes only to the addresses checked (its own resolver,
//!   so there is no second lookup);
//! - every redirect hop is checked the same way, up to [`MAX_REDIRECTS`];
//! - proxy settings are ignored, so the lookup is always its own.
//!
//! A library that needs a plain `reqwest::Client` for one base URL (an MCP
//! transport, an LLM SDK, an OAuth client) gets one from
//! [`GuardedClientBuilder::build_for_base_url`] or [`Guard::reqwest012_client`]:
//! the base URL is checked when it is built and the resolver and redirect rules
//! are the same.
//!
//! Tests and local development may reach private addresses: set
//! `DISTRI_ALLOW_PRIVATE_FETCH=1`, or call [`set_allow_private`]. Neither is set
//! by default, so a deployed server is strict.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use reqwest::Url;

/// Redirects a guarded client follows before it stops.
pub const MAX_REDIRECTS: usize = 10;

/// The environment variable that lets requests reach private addresses
/// (tests and local development only).
pub const ALLOW_PRIVATE_ENV: &str = "DISTRI_ALLOW_PRIVATE_FETCH";

/// The message a caller may show for a refused destination: it names no
/// address and no reason.
pub const REFUSED_MESSAGE: &str =
    "this URL is not allowed: requests may only go to public internet addresses";

/// Why a destination was refused. The reason is for logs, not for callers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub reason: String,
}

impl Refused {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The reason (an address, a host) stays in logs.
        f.write_str(REFUSED_MESSAGE)
    }
}

impl std::error::Error for Refused {}

/// Whether `err`, or any error under it, is a [`Refused`].
pub fn is_refused(err: &(dyn std::error::Error + 'static)) -> bool {
    refusal(err).is_some()
}

/// The [`Refused`] in `err`'s chain, if any.
pub fn refusal<'a>(err: &'a (dyn std::error::Error + 'static)) -> Option<&'a Refused> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(r) = e.downcast_ref::<Refused>() {
            return Some(r);
        }
        cur = e.source();
    }
    None
}

// 0 = not read yet, 1 = strict, 2 = private allowed.
static ALLOW_PRIVATE: AtomicU8 = AtomicU8::new(0);

/// Whether requests may reach private addresses: [`set_allow_private`], else
/// `DISTRI_ALLOW_PRIVATE_FETCH` (`1` or `true`), else no. The distri and
/// distri-cloud test runs set the variable to reach their mock servers.
pub fn allow_private() -> bool {
    match ALLOW_PRIVATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let from_env = std::env::var(ALLOW_PRIVATE_ENV)
                .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
                .unwrap_or(false);
            let _ = ALLOW_PRIVATE.compare_exchange(
                0,
                if from_env { 2 } else { 1 },
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            ALLOW_PRIVATE.load(Ordering::Relaxed) == 2
        }
    }
}

/// Set for the whole process whether requests may reach private addresses
/// (tests only). Clients built before keep what they were built with.
pub fn set_allow_private(allow: bool) {
    ALLOW_PRIVATE.store(if allow { 2 } else { 1 }, Ordering::Relaxed);
}

/// URL prefixes the operator configured as this server's own (its MCP apps on
/// loopback): [`is_trusted_url`] lets them through unguarded.
static TRUSTED_PREFIXES: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

/// Trust every URL under `prefix` (scheme, host, port and path, e.g.
/// `http://127.0.0.1:8080/mcp-apps/`). Only for URLs the operator sets, never
/// for one a user gave.
pub fn trust_url_prefix(prefix: &str) {
    let Ok(parsed) = Url::parse(prefix) else {
        tracing::warn!(target: "net_guard", "trusted prefix is not a URL: ignored");
        return;
    };
    let mut list = TRUSTED_PREFIXES.write().unwrap_or_else(|e| e.into_inner());
    let p = parsed.as_str().to_string();
    if !list.contains(&p) {
        list.push(p);
    }
}

/// Whether `url` (as parsed, so `..` segments are already gone) is under a
/// prefix given to [`trust_url_prefix`].
pub fn is_trusted_url(url: &Url) -> bool {
    let list = TRUSTED_PREFIXES.read().unwrap_or_else(|e| e.into_inner());
    list.iter().any(|p| url.as_str().starts_with(p.as_str()))
}

/// Whether an address is a public one a request may reach.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.is_unspecified()
        || ip.is_documentation()
        || o[0] == 0 // 0/8 "this network"
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64/10 shared (CGNAT)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0/24 protocol assignments
        || (o[0] == 192 && o[1] == 88 && o[2] == 99) // 192.88.99/24 6to4 relay
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // 198.18/15 benchmarking
        || o[0] >= 240) // 240/4 reserved
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    // Local-use NAT64 (64:ff9b:1::/48, RFC 8215) translates into a site's own
    // network, whatever v4 address its tail names: refused outright.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001 {
        return false;
    }
    if let Some(v4) = embedded_v4(ip) {
        return is_public_v4(v4);
    }
    // Teredo (2001::/32): the server's v4 in bits 32-63, the client's v4
    // inverted in the last 32 bits. Both must be public.
    if s[0] == 0x2001 && s[1] == 0 {
        let server = Ipv4Addr::new((s[2] >> 8) as u8, s[2] as u8, (s[3] >> 8) as u8, s[3] as u8);
        let client = Ipv4Addr::new(
            !(s[6] >> 8) as u8,
            !s[6] as u8,
            !(s[7] >> 8) as u8,
            !s[7] as u8,
        );
        return is_public_v4(server) && is_public_v4(client);
    }
    // Only global unicast (2000::/3) is public.
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && s[1] == 0x0db8) // 2001:db8::/32 documentation
        && !(s[0] == 0x2001 && s[1] < 0x0200) // 2001::/23 IETF protocol assignments
        && !(s[0] == 0x3fff && s[1] < 0x1000) // 3fff::/20 documentation (RFC 9637)
}

/// The v4 address inside an IPv4-mapped (`::ffff:a.b.c.d`), IPv4-translated
/// (`::ffff:0:a.b.c.d`), IPv4-compatible (`::a.b.c.d`), well-known NAT64
/// (`64:ff9b::/96`) or 6to4 (`2002:aabb:ccdd::/48`) address. The local-use
/// NAT64 prefix (`64:ff9b:1::/48`) is refused before this is asked.
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4);
    }
    let s = ip.segments();
    if s[0] == 0x2002 {
        return Some(Ipv4Addr::new(
            (s[1] >> 8) as u8,
            s[1] as u8,
            (s[2] >> 8) as u8,
            s[2] as u8,
        ));
    }
    let tail = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
    if s[..6] == [0, 0, 0, 0, 0, 0] && !(s[6] == 0 && s[7] <= 1) {
        return Some(tail); // ::a.b.c.d (:: and ::1 are judged as v6)
    }
    if s[..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0 {
        return Some(tail); // ::ffff:0:a.b.c.d
    }
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        return Some(tail);
    }
    None
}

/// Whether a host name names something inside a network, not on the internet:
/// `localhost` and `*.localhost`, `*.local` (and `*.cluster.local`),
/// `*.internal`, `*.svc`, `*.lan`, `*.home.arpa`, `*.intranet`, and any name of
/// one label.
pub fn is_internal_hostname(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || !h.contains('.') {
        return true;
    }
    const SUFFIXES: &[&str] = &[
        "localhost",
        "local",
        "internal",
        "svc",
        "lan",
        "intranet",
        "home.arpa",
        "localdomain",
    ];
    SUFFIXES
        .iter()
        .any(|s| h == *s || h.ends_with(&format!(".{s}")))
}

/// What a guarded request may reach. [`Guard::current`] is what servers use;
/// [`Guard::STRICT`] ignores the test switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guard {
    allow_private: bool,
}

impl Guard {
    /// Public addresses only, whatever the environment says.
    pub const STRICT: Guard = Guard {
        allow_private: false,
    };

    /// Strict unless private addresses are allowed for tests ([`allow_private`]).
    pub fn current() -> Self {
        Guard {
            allow_private: allow_private(),
        }
    }

    /// Whether this guard lets requests reach private addresses.
    pub fn allows_private(&self) -> bool {
        self.allow_private
    }

    /// Check a URL before it is sent: an `http` or `https` scheme, and a host
    /// that is neither an internal name nor a non-public IP literal. A host
    /// name's addresses are checked when it is looked up.
    pub fn check_url(&self, url: &Url) -> Result<(), Refused> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Refused::new(format!("scheme {}", url.scheme())));
        }
        if self.allow_private {
            return Ok(());
        }
        let Some(host) = url.host_str() else {
            return Err(Refused::new("no host"));
        };
        // The URL parser has already normalised IP literals (`127.1`,
        // `0x7f000001`, `[::ffff:7f00:1]`); a v6 literal keeps its brackets.
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        match bare.parse::<IpAddr>() {
            Ok(ip) => check_ip(ip),
            Err(_) if is_internal_hostname(host) => {
                Err(Refused::new(format!("internal host name {host}")))
            }
            Err(_) => Ok(()),
        }
    }

    /// [`Self::check_url`] for a URL as text.
    pub fn check_url_str(&self, url: &str) -> Result<(), Refused> {
        let parsed = Url::parse(url.trim()).map_err(|_| Refused::new("not a URL"))?;
        self.check_url(&parsed)
    }

    /// A builder for a [`GuardedClient`]: timeouts, headers and redirect rules
    /// may be added; the resolver, the redirect check and the proxy setting
    /// may not be changed.
    pub fn client_builder(&self) -> GuardedClientBuilder {
        GuardedClientBuilder {
            guard: *self,
            redirect_guard: *self,
            lookup: system_lookup(),
            timeout: None,
            connect_timeout: None,
            user_agent: None,
            default_headers: None,
            redirects: Redirects::Checked(None),
        }
    }

    /// A guarded client with no other settings.
    pub fn client(&self) -> GuardedClient {
        self.client_builder()
            .build()
            .expect("a guarded reqwest client builds")
    }

    /// [`Self::client_builder`], looking names up with `lookup` instead of the
    /// system resolver. The addresses it answers are checked the same way.
    /// For tests that need a name to resolve to a given address.
    #[doc(hidden)]
    pub fn client_builder_with_lookup(&self, lookup: Lookup) -> GuardedClientBuilder {
        let mut b = self.client_builder();
        b.lookup = lookup;
        b
    }

    /// A `reqwest` 0.12 client (the version `async-openai` and `oauth2` use)
    /// with the guard's resolver, redirect check (or no redirects) and no
    /// proxy. `base_url`, when given, is checked now: the library sends to it
    /// without passing through [`Self::check_url`]. A caller that sends to
    /// other URLs with it checks each with [`Self::check_url_str`] first.
    pub fn reqwest012_client(
        &self,
        base_url: Option<&str>,
        follow_redirects: bool,
        timeout: Option<Duration>,
    ) -> Result<reqwest_012::Client, FetchError> {
        if let Some(base) = base_url {
            self.check_url_str(base).map_err(FetchError::Refused)?;
        }
        let guard = *self;
        let policy = if follow_redirects {
            reqwest_012::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                match guard.check_url(attempt.url()) {
                    Ok(()) => attempt.follow(),
                    Err(refused) => {
                        tracing::warn!(target: "net_guard", reason = %refused.reason, "redirect refused");
                        attempt.error(refused)
                    }
                }
            })
        } else {
            reqwest_012::redirect::Policy::none()
        };
        let mut builder = reqwest_012::Client::builder()
            .dns_resolver(Arc::new(GuardedResolver {
                guard: *self,
                lookup: system_lookup(),
            }))
            .redirect(policy)
            .no_proxy();
        if let Some(t) = timeout {
            builder = builder.timeout(t);
        }
        builder
            .build()
            .map_err(|e| FetchError::Build(e.to_string()))
    }
}

fn check_ip(ip: IpAddr) -> Result<(), Refused> {
    if is_public_ip(ip) {
        Ok(())
    } else {
        Err(Refused::new(format!("non-public address {ip}")))
    }
}

/// How a guarded client looks a name up: the system resolver, or a stub in
/// tests. Whatever it answers is checked.
pub type Lookup = Arc<dyn Fn(String) -> LookupFuture + Send + Sync>;

/// What a [`Lookup`] answers.
pub type LookupFuture = Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send>>;

fn system_lookup() -> Lookup {
    Arc::new(|host: String| -> LookupFuture {
        Box::pin(async move {
            Ok(tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .collect::<Vec<_>>())
        })
    })
}

type RedirectAlso = Box<dyn Fn(&reqwest::redirect::Attempt) -> bool + Send + Sync>;

enum Redirects {
    /// Every hop checked, then `also` asked (when given).
    Checked(Option<RedirectAlso>),
    /// Never followed: a redirect comes back as the response.
    None,
}

/// Builds a [`GuardedClient`]. See [`Guard::client_builder`].
pub struct GuardedClientBuilder {
    guard: Guard,
    /// Checks redirect hops: the client's guard, or [`Guard::STRICT`].
    redirect_guard: Guard,
    lookup: Lookup,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    user_agent: Option<String>,
    default_headers: Option<reqwest::header::HeaderMap>,
    redirects: Redirects,
}

impl GuardedClientBuilder {
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = Some(t);
        self
    }

    pub fn connect_timeout(mut self, t: Duration) -> Self {
        self.connect_timeout = Some(t);
        self
    }

    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = Some(ua.into());
        self
    }

    pub fn default_headers(mut self, headers: reqwest::header::HeaderMap) -> Self {
        self.default_headers = Some(headers);
        self
    }

    /// Check redirect hops strictly even when the client's guard allows
    /// private addresses (tests: a first hop to a local server).
    #[doc(hidden)]
    pub fn strict_redirects(mut self) -> Self {
        self.redirect_guard = Guard::STRICT;
        self
    }

    /// Follow no redirect: it comes back as the response.
    pub fn no_redirects(mut self) -> Self {
        self.redirects = Redirects::None;
        self
    }

    /// Follow a redirect only when, after the guard's check, `also` says so.
    pub fn redirect_also(
        mut self,
        also: impl Fn(&reqwest::redirect::Attempt) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.redirects = Redirects::Checked(Some(Box::new(also)));
        self
    }

    fn reqwest_builder(self) -> reqwest::ClientBuilder {
        let guard = self.redirect_guard;
        let policy = match self.redirects {
            Redirects::None => reqwest::redirect::Policy::none(),
            Redirects::Checked(also) => reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                if let Err(refused) = guard.check_url(attempt.url()) {
                    tracing::warn!(target: "net_guard", reason = %refused.reason, "redirect refused");
                    return attempt.error(refused);
                }
                match &also {
                    Some(f) if !f(&attempt) => attempt.stop(),
                    _ => attempt.follow(),
                }
            }),
        };
        let mut b = reqwest::Client::builder()
            .dns_resolver(Arc::new(GuardedResolver {
                guard: self.guard,
                lookup: self.lookup,
            }))
            .redirect(policy)
            .no_proxy();
        if let Some(t) = self.timeout {
            b = b.timeout(t);
        }
        if let Some(t) = self.connect_timeout {
            b = b.connect_timeout(t);
        }
        if let Some(ua) = self.user_agent {
            b = b.user_agent(ua);
        }
        if let Some(h) = self.default_headers {
            b = b.default_headers(h);
        }
        b
    }

    pub fn build(self) -> Result<GuardedClient, reqwest::Error> {
        let guard = self.guard;
        Ok(GuardedClient {
            inner: self.reqwest_builder().build()?,
            guard,
        })
    }

    /// A plain client for a library that sends to `base_url` itself (an MCP
    /// transport). The base URL is checked now; names are checked when they
    /// are looked up and every redirect hop is checked.
    pub fn build_for_base_url(self, base_url: &str) -> Result<reqwest::Client, FetchError> {
        self.guard
            .check_url_str(base_url)
            .map_err(FetchError::Refused)?;
        self.reqwest_builder()
            .build()
            .map_err(|e| FetchError::Build(e.to_string()))
    }
}

/// A `reqwest` client whose every request is checked by the guard: built by
/// [`Guard::client`] or [`Guard::client_builder`].
#[derive(Clone, Debug)]
pub struct GuardedClient {
    inner: reqwest::Client,
    guard: Guard,
}

impl GuardedClient {
    pub fn guard(&self) -> Guard {
        self.guard
    }

    pub fn request(&self, method: reqwest::Method, url: impl reqwest::IntoUrl) -> GuardedRequest {
        GuardedRequest {
            inner: self.inner.request(method, url),
            guard: self.guard,
        }
    }

    pub fn get(&self, url: impl reqwest::IntoUrl) -> GuardedRequest {
        self.request(reqwest::Method::GET, url)
    }

    pub fn post(&self, url: impl reqwest::IntoUrl) -> GuardedRequest {
        self.request(reqwest::Method::POST, url)
    }

    pub fn put(&self, url: impl reqwest::IntoUrl) -> GuardedRequest {
        self.request(reqwest::Method::PUT, url)
    }

    pub fn patch(&self, url: impl reqwest::IntoUrl) -> GuardedRequest {
        self.request(reqwest::Method::PATCH, url)
    }

    pub fn delete(&self, url: impl reqwest::IntoUrl) -> GuardedRequest {
        self.request(reqwest::Method::DELETE, url)
    }
}

/// A request of a [`GuardedClient`]. [`Self::send`] checks its URL first.
#[derive(Debug)]
pub struct GuardedRequest {
    inner: reqwest::RequestBuilder,
    guard: Guard,
}

impl GuardedRequest {
    fn map(self, f: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder) -> Self {
        GuardedRequest {
            inner: f(self.inner),
            guard: self.guard,
        }
    }

    pub fn header<K, V>(self, key: K, value: V) -> Self
    where
        reqwest::header::HeaderName: TryFrom<K>,
        <reqwest::header::HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        reqwest::header::HeaderValue: TryFrom<V>,
        <reqwest::header::HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        self.map(|r| r.header(key, value))
    }

    pub fn headers(self, headers: reqwest::header::HeaderMap) -> Self {
        self.map(|r| r.headers(headers))
    }

    pub fn bearer_auth<T: std::fmt::Display>(self, token: T) -> Self {
        self.map(|r| r.bearer_auth(token))
    }

    pub fn basic_auth<U: std::fmt::Display, P: std::fmt::Display>(
        self,
        username: U,
        password: Option<P>,
    ) -> Self {
        self.map(|r| r.basic_auth(username, password))
    }

    pub fn body<T: Into<reqwest::Body>>(self, body: T) -> Self {
        self.map(|r| r.body(body))
    }

    pub fn json<T: serde::Serialize + ?Sized>(self, json: &T) -> Self {
        self.map(|r| r.json(json))
    }

    pub fn form<T: serde::Serialize + ?Sized>(self, form: &T) -> Self {
        self.map(|r| r.form(form))
    }

    pub fn query<T: serde::Serialize + ?Sized>(self, query: &T) -> Self {
        self.map(|r| r.query(query))
    }

    pub fn timeout(self, t: Duration) -> Self {
        self.map(|r| r.timeout(t))
    }

    pub fn multipart(self, form: reqwest::multipart::Form) -> Self {
        self.map(|r| r.multipart(form))
    }

    /// Check the URL, then send.
    pub async fn send(self) -> Result<reqwest::Response, FetchError> {
        let (client, request) = self.inner.build_split();
        let request = request.map_err(FetchError::Http)?;
        if let Err(refused) = self.guard.check_url(request.url()) {
            tracing::warn!(target: "net_guard", reason = %refused.reason, "request refused");
            return Err(FetchError::Refused(refused));
        }
        client.execute(request).await.map_err(FetchError::from)
    }
}

/// A guarded request's failure: its destination was refused, the client could
/// not be built, or the request failed.
#[derive(Debug)]
pub enum FetchError {
    Refused(Refused),
    Build(String),
    Http(reqwest::Error),
}

impl FetchError {
    pub fn is_refused(&self) -> bool {
        matches!(self, FetchError::Refused(_))
    }

    /// The error without its URL, which may carry secrets.
    pub fn without_url(self) -> Self {
        match self {
            FetchError::Http(e) => FetchError::Http(e.without_url()),
            other => other,
        }
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, FetchError::Http(e) if e.is_timeout())
    }

    pub fn is_connect(&self) -> bool {
        matches!(self, FetchError::Http(e) if e.is_connect())
    }
}

impl From<reqwest::Error> for FetchError {
    fn from(e: reqwest::Error) -> Self {
        // A refusal from the resolver or the redirect policy arrives inside a
        // reqwest error.
        match refusal(&e) {
            Some(r) => FetchError::Refused(r.clone()),
            None => FetchError::Http(e),
        }
    }
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Refused(_) => f.write_str(REFUSED_MESSAGE),
            FetchError::Build(e) => write!(f, "HTTP client: {e}"),
            FetchError::Http(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FetchError::Refused(r) => Some(r),
            FetchError::Build(_) => None,
            FetchError::Http(e) => Some(e),
        }
    }
}

/// Looks a name up once and answers only addresses it checked: a name with
/// any non-public address is refused whole.
struct GuardedResolver {
    guard: Guard,
    lookup: Lookup,
}

impl GuardedResolver {
    fn resolve_host(
        &self,
        host: String,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>>>
                + Send,
        >,
    > {
        let guard = self.guard;
        let lookup = self.lookup.clone();
        Box::pin(async move { resolve_checked_with(&host, guard, &lookup).await })
    }
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let fut = self.resolve_host(name.as_str().to_string());
        Box::pin(async move {
            let addrs = fut.await?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

impl reqwest_012::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest_012::dns::Name) -> reqwest_012::dns::Resolving {
        let fut = self.resolve_host(name.as_str().to_string());
        Box::pin(async move {
            let addrs = fut.await?;
            Ok(Box::new(addrs.into_iter()) as reqwest_012::dns::Addrs)
        })
    }
}

/// Check the addresses `host` resolved to: refused when the guard is strict
/// and any of them is not public (all of them, so a name that mixes public
/// and private records is refused), or when there are none.
pub fn check_resolved(
    host: &str,
    addrs: &[SocketAddr],
    guard: Guard,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if addrs.is_empty() {
        return Err(format!("no addresses for {host}").into());
    }
    if !guard.allow_private {
        if let Some(bad) = addrs.iter().find(|a| !is_public_ip(a.ip())) {
            tracing::warn!(target: "net_guard", %host, addr = %bad.ip(), "host resolves to a non-public address: refused");
            return Err(Box::new(Refused::new(format!(
                "{host} resolves to a non-public address"
            ))));
        }
    }
    Ok(())
}

/// Look `host` up with the system resolver and check every address.
pub async fn resolve_checked(
    host: &str,
    guard: Guard,
) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
    resolve_checked_with(host, guard, &system_lookup()).await
}

async fn resolve_checked_with(
    host: &str,
    guard: Guard,
    lookup: &Lookup,
) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
    if !guard.allow_private && is_internal_hostname(host) {
        tracing::warn!(target: "net_guard", %host, "internal host name refused");
        return Err(Box::new(Refused::new(format!("internal host name {host}"))));
    }
    let addrs = lookup(host.to_string()).await?;
    check_resolved(host, &addrs, guard)?;
    Ok(addrs)
}
