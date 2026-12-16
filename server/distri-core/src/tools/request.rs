//! HTTP request execution with variable resolution.
//!
//! Provides `execute_http_request` which resolves `$VAR_NAME` references,
//! handles `x-connection-id` OAuth injection, and executes the request.
//!
//! Used by the `POST /request` server route.

use std::collections::HashMap;

use distri_types::http_request::{HttpMethod, HttpRequestInput, HttpRequestResponse};

use crate::connections::{ConnectionResolver, DefaultResolver, ResolveCtx};
use crate::tools::resolve::{
    extract_vars, extract_vars_from_value, resolve_all, resolve_all_tracked, substitute_string,
    ResolveContext,
};

/// Useful response headers to include (skip noise like cache-control, x-powered-by).
const USEFUL_HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "location",
    "retry-after",
    "x-request-id",
    "x-ratelimit-limit",
    "x-ratelimit-remaining",
    "x-ratelimit-reset",
    "www-authenticate",
    "link",
];

/// What a request may resolve from the workspace: its `$VAR_NAME` secrets
/// (and run env vars) and its connections (`x-connection-id`), and where it
/// may go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretAccess {
    /// Any variable, any URL: a run in its owner's own scope (a member, an
    /// API key, a schedule, a bot). A secret bound to hosts still goes only
    /// to them (T7145), whatever the access.
    Full,
    /// An http tool in a run that acts for an end user (see [`Limits`]).
    Limited(Limits),
    /// Nothing: a request that names a `$VAR` or `x-connection-id` is refused.
    /// The `/request` proxy called with an end user's token.
    None,
}

/// What an http tool may use in a run that acts for an end user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// The tool's `base_url` (may itself name variables): requests that use a
    /// secret or a connection go only to its origin (scheme, host, port),
    /// checked after substitution.
    pub base_url: String,
    /// The only variables it may resolve: those its own config names. A
    /// variable the model writes into a call is refused.
    pub vars: Vec<String>,
    /// The only connection it may use: the `x-connection-id` its own config
    /// sets.
    pub connection: Option<String>,
    /// Every request goes to the base URL's origin, with or without secrets
    /// (a tool the caller or the model supplied).
    pub pinned: bool,
}

impl SecretAccess {
    /// The access of an http tool in a run: full for the owner's own runs.
    /// In an end user's run, a tool the caller or the model supplied gets no
    /// secrets or connections and stays on its base URL's origin; an agent's
    /// own tool gets only what its config names, toward that origin.
    pub fn for_http_tool(
        identity: &distri_types::RunIdentity,
        caller_supplied: bool,
        config: &distri_types::http_request::HttpFactoryConfig,
    ) -> Self {
        if !identity.is_end_user() {
            return SecretAccess::Full;
        }
        if caller_supplied {
            return SecretAccess::Limited(Limits {
                base_url: config.base_url.clone(),
                vars: Vec::new(),
                connection: None,
                pinned: true,
            });
        }
        let mut vars = extract_vars(&config.base_url);
        for (k, v) in &config.headers {
            vars.extend(extract_vars(k));
            vars.extend(extract_vars(v));
        }
        vars.sort();
        vars.dedup();
        let connection = config
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-connection-id"))
            .map(|(_, v)| v.clone());
        SecretAccess::Limited(Limits {
            base_url: config.base_url.clone(),
            vars,
            connection,
            pinned: false,
        })
    }
}

/// `scheme://host:port` of `url`, or `None` when it does not parse or has no host.
fn origin_of(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    parsed.host_str()?;
    Some(parsed.origin().ascii_serialization())
}

/// The refusal for a request that would send a workspace secret to a host
/// not in its allowed hosts (T7145).
pub const SECRET_HOST_REFUSED: &str = "secret not allowed for this host";

/// Whether `url` may carry a secret whose allowed hosts are `hosts`: an
/// `https` URL whose host and port match an entry. An entry is a host
/// (`api.example.com`, port 443) or a host and port (`api.example.com:8443`);
/// hosts compare as the URL standard reads them (case, IDNA). Anything else
/// in an entry (a scheme, a path, a user) makes it match nothing.
pub fn host_allowed(url: &str, hosts: &[String]) -> bool {
    let Ok(target) = reqwest::Url::parse(url) else {
        return false;
    };
    if target.scheme() != "https" {
        return false;
    }
    let (Some(host), Some(port)) = (target.host_str(), target.port_or_known_default()) else {
        return false;
    };
    hosts.iter().filter_map(|e| parse_host_entry(e)).any(|(h, p)| h == host && p == port)
}

/// An allowed-hosts entry, normalized: the host as the URL standard reads
/// it (lowercase, IDNA), with `:port` only when it is not 443. `None` when
/// the entry is not a bare host or `host:port` (a scheme, a path, a user, a
/// query, whitespace). Hosts store entries in this form.
pub fn normalize_host_entry(entry: &str) -> Option<String> {
    let (host, port) = parse_host_entry(entry)?;
    Some(if port == 443 {
        host
    } else {
        format!("{host}:{port}")
    })
}

fn parse_host_entry(entry: &str) -> Option<(String, u16)> {
    let entry = entry.trim();
    if entry.is_empty()
        || entry.chars().any(char::is_whitespace)
        || entry.contains(['/', '\\', '@', '?', '#'])
    {
        return None;
    }
    let parsed = reqwest::Url::parse(&format!("https://{entry}")).ok()?;
    Some((parsed.host_str()?.to_string(), parsed.port_or_known_default()?))
}

/// The refusal for a request that names a secret or connection it may not use.
const SECRETS_REFUSED: &str = "this request may not use workspace secrets ($VAR) or connections \
     (x-connection-id): they are not available to this caller, or not toward this URL";

/// Execute an HTTP request with variable resolution.
///
/// Resolves `$VAR_NAME` references in url, headers, and body from the
/// provided `ResolveContext`. Handles `x-connection-id` for OAuth Bearer
/// token injection. `access` says whether it may (see [`SecretAccess`]).
pub async fn execute_http_request(
    input: &HttpRequestInput,
    resolve_ctx: &ResolveContext,
    stores: Option<&distri_types::stores::InitializedStores>,
    access: &SecretAccess,
) -> Result<HttpRequestResponse, anyhow::Error> {
    // 1. Check for x-connection-id (consumed, not forwarded). Header names
    // are case-insensitive: any spelling is the connection header.
    let connection_id = input
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-connection-id"))
        .map(|(_, v)| v.clone());

    // 2. Collect all $VAR references
    let mut all_vars = extract_vars(&input.url);
    for (k, v) in &input.headers {
        all_vars.extend(extract_vars(k));
        all_vars.extend(extract_vars(v));
    }
    if let Some(ref body) = input.body {
        all_vars.extend(extract_vars_from_value(body));
    }
    all_vars.sort();
    all_vars.dedup();

    // 2b. What this caller may use, and where it may go.
    let uses_secrets = connection_id.is_some() || !all_vars.is_empty();
    let allowed_origin = match access {
        SecretAccess::Full => None,
        SecretAccess::None => {
            if uses_secrets {
                anyhow::bail!(SECRETS_REFUSED);
            }
            None
        }
        SecretAccess::Limited(limits) => {
            if all_vars.iter().any(|v| !limits.vars.contains(v)) {
                anyhow::bail!(SECRETS_REFUSED);
            }
            if connection_id.is_some() && connection_id != limits.connection {
                anyhow::bail!(SECRETS_REFUSED);
            }
            // The base URL's own variables are the config's: resolve them to
            // learn its origin.
            let base_vars = extract_vars(&limits.base_url);
            let base_resolved = resolve_all(&base_vars, resolve_ctx)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            let origin = origin_of(&substitute_string(&limits.base_url, &base_resolved));
            (limits.pinned || uses_secrets).then_some(origin)
        }
    };

    // 3. Resolve variables
    let tracked = resolve_all_tracked(&all_vars, resolve_ctx)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let resolved = tracked.values;

    // 4. Substitute resolved values
    let url = substitute_string(&input.url, &resolved);
    // A workspace secret bound to hosts goes only to them, whoever wrote the
    // request (T7145). Checked on the URL as sent; redirects are off below.
    for (name, hosts) in &tracked.restricted {
        if !host_allowed(&url, hosts) {
            let host = reqwest::Url::parse(&url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_default();
            tracing::warn!(secret = %name, %host, "secret not allowed for this host: request refused");
            anyhow::bail!("{SECRET_HOST_REFUSED}: ${name} may not be sent to {host:?}");
        }
    }
    let bound_to_hosts = !tracked.restricted.is_empty();
    if let Some(allowed) = &allowed_origin {
        if allowed.is_none() || &origin_of(&url) != allowed {
            anyhow::bail!(if uses_secrets {
                SECRETS_REFUSED
            } else {
                "this tool may only call its own base URL"
            });
        }
    }
    let headers: HashMap<String, String> = input
        .headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("x-connection-id"))
        .map(|(k, v)| {
            (
                substitute_string(k, &resolved),
                substitute_string(v, &resolved),
            )
        })
        .collect();
    let body = input
        .body
        .as_ref()
        .map(|b| distri_types::resolve::substitute_value(b, &resolved));

    // 5. Build request headers
    let mut header_map = reqwest::header::HeaderMap::new();
    let mut has_content_type = false;

    for (key, value) in &headers {
        if let (Ok(name), Ok(hval)) = (
            reqwest::header::HeaderName::from_bytes(key.to_lowercase().as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            if name == reqwest::header::CONTENT_TYPE {
                has_content_type = true;
            }
            header_map.insert(name, hval);
        }
    }

    // 6. If x-connection-id was present, resolve via unified resolver and
    // inject the resulting HTTP headers (Bearer for OAuth, templated header
    // for Custom with auth_header_template).
    if let Some(ref conn_id) = connection_id {
        let stores = stores
            .ok_or_else(|| anyhow::anyhow!("stores not available for connection resolution"))?;
        let resolve_ctx = ResolveCtx::new(stores);
        let resolved = DefaultResolver
            .resolve(conn_id, &resolve_ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        for (k, v) in resolved.http_headers {
            if let (Ok(name), Ok(hval)) = (
                reqwest::header::HeaderName::from_bytes(k.to_lowercase().as_bytes()),
                reqwest::header::HeaderValue::from_str(&v),
            ) {
                header_map.insert(name, hval);
            }
        }
    }

    // 7. Build and send request
    // Outside the owner's scope a redirect may not leave the origin: the
    // secrets checked for the first URL would otherwise follow it.
    let client = if bound_to_hosts {
        // A redirect would take the secret to a host it was not checked for.
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?
    } else if *access == SecretAccess::Full {
        reqwest::Client::new()
    } else {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let first = attempt.previous().first().map(|u| u.origin());
                if first.is_some_and(|o| o == attempt.url().origin()) && attempt.previous().len() < 10 {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()?
    };
    let method_str = input.method.to_string();
    let mut request = match input.method {
        HttpMethod::GET => client.get(&url),
        HttpMethod::POST => client.post(&url),
        HttpMethod::PUT => client.put(&url),
        HttpMethod::PATCH => client.patch(&url),
        HttpMethod::DELETE => client.delete(&url),
    };

    request = request.headers(header_map);

    if let Some(ref body) = body {
        if method_str != "GET" && method_str != "DELETE" {
            if !has_content_type {
                request = request.json(body);
            } else {
                let body_str = match body {
                    serde_json::Value::String(s) => s.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                request = request.body(body_str);
            }
        }
    }

    let response = request
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await?;

    // 8. Read response
    let status = response.status().as_u16();
    let response_headers: HashMap<String, String> = response
        .headers()
        .iter()
        .filter(|(k, _)| USEFUL_HEADERS.contains(&k.as_str()))
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
        .collect();

    let content_type = response_headers
        .get("content-type")
        .map(|s| s.to_lowercase())
        .unwrap_or_default();

    let response_text = response.text().await.unwrap_or_default();

    let body = if content_type.contains("application/json") {
        serde_json::from_str(&response_text)
            .unwrap_or_else(|_| serde_json::Value::String(response_text))
    } else if response_text.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(response_text)
    };

    Ok(HttpRequestResponse {
        status,
        ok: (200..300).contains(&status),
        headers: response_headers,
        body,
    })
}
