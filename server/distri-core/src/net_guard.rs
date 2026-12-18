//! Outbound requests to a URL a user, a workspace or an agent chose go only to
//! public addresses.
//!
//! [`Guard::client_builder`] makes a `reqwest` client that
//! - looks a host up once, refuses it when any of its addresses is not public,
//!   and connects only to the addresses it checked (its own resolver, so there
//!   is no second lookup);
//! - checks every redirect hop the same way, up to [`MAX_REDIRECTS`];
//! - ignores proxy settings, so the lookup is always its own.
//!
//! A URL with an IP literal never reaches a resolver: [`Guard::check_url`] (and
//! [`Guard::send`], which calls it) checks it before the request goes out.
//! Callers send through [`Guard::send`], or call [`Guard::check_url`] first.
//!
//! Tests and local development may reach private addresses: set
//! `DISTRI_ALLOW_PRIVATE_FETCH=1`, or call [`set_allow_private`]. Neither is set
//! by default, so a deployed server is strict.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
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
/// `DISTRI_ALLOW_PRIVATE_FETCH` (`1` or `true`), else no. distri-core's own unit
/// tests start allowed, to reach their local mock servers.
pub fn allow_private() -> bool {
    match ALLOW_PRIVATE.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let from_env = std::env::var(ALLOW_PRIVATE_ENV)
                .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
                .unwrap_or(cfg!(test));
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
    if let Some(v4) = embedded_v4(ip) {
        return is_public_v4(v4);
    }
    let s = ip.segments();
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
}

/// The v4 address inside an IPv4-mapped (`::ffff:a.b.c.d`), IPv4-translated
/// (`::ffff:0:a.b.c.d`), IPv4-compatible (`::a.b.c.d`), NAT64 (`64:ff9b::/96`
/// and the local-use `64:ff9b:1::/48`) or 6to4 (`2002:aabb:ccdd::/48`) address.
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
    if s[0] == 0x0064 && s[1] == 0xff9b && (s[2..6] == [0, 0, 0, 0] || s[2] == 0x0001) {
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
        let parsed = Url::parse(url).map_err(|_| Refused::new("not a URL"))?;
        self.check_url(&parsed)
    }

    /// A client builder with the guard's resolver, its redirect policy and no
    /// proxy. Add timeouts, headers and the like; do not replace the resolver,
    /// the redirect policy or the proxy.
    pub fn client_builder(&self) -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .dns_resolver(Arc::new(GuardedResolver { guard: *self }))
            .redirect(self.redirect_policy(None))
            .no_proxy()
    }

    /// A guarded client with no other settings.
    pub fn client(&self) -> reqwest::Client {
        self.client_builder()
            .build()
            .expect("a guarded reqwest client builds")
    }

    /// A redirect policy that checks every hop (up to [`MAX_REDIRECTS`]) and
    /// then asks `also`, when given, whether to follow it.
    pub fn redirect_policy(
        &self,
        also: Option<Box<dyn Fn(&reqwest::redirect::Attempt) -> bool + Send + Sync>>,
    ) -> reqwest::redirect::Policy {
        let guard = *self;
        reqwest::redirect::Policy::custom(move |attempt| {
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
        })
    }

    /// Check the request's URL, then send it. `req` should come from a client
    /// built with [`Self::client_builder`].
    pub async fn send(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, FetchError> {
        let (client, request) = req.build_split();
        let request = request.map_err(FetchError::Http)?;
        if let Err(refused) = self.check_url(request.url()) {
            tracing::warn!(target: "net_guard", reason = %refused.reason, "request refused");
            return Err(FetchError::Refused(refused));
        }
        client.execute(request).await.map_err(FetchError::from)
    }
}

fn check_ip(ip: IpAddr) -> Result<(), Refused> {
    if is_public_ip(ip) {
        Ok(())
    } else {
        Err(Refused::new(format!("non-public address {ip}")))
    }
}

/// A guarded request's failure: its destination was refused, or the request
/// failed.
#[derive(Debug)]
pub enum FetchError {
    Refused(Refused),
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
            FetchError::Http(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for FetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FetchError::Refused(r) => Some(r),
            FetchError::Http(e) => Some(e),
        }
    }
}

/// Looks a name up once and answers only addresses it checked: a name with
/// any non-public address is refused whole.
struct GuardedResolver {
    guard: Guard,
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let guard = self.guard;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = resolve_checked(&host, guard).await?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// Look `host` up and check every address (all of them, so a name that
/// mixes public and private records is refused).
pub async fn resolve_checked(
    host: &str,
    guard: Guard,
) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
    if !guard.allow_private && is_internal_hostname(host) {
        tracing::warn!(target: "net_guard", %host, "internal host name refused");
        return Err(Box::new(Refused::new(format!("internal host name {host}"))));
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 0)).await?.collect();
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
    Ok(addrs)
}
