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
    extract_vars, extract_vars_from_value, resolve_all, substitute_string, ResolveContext,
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
/// (and run env vars) and its connections (`x-connection-id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretAccess {
    /// Wherever the request goes: a run in its owner's own scope (a member,
    /// an API key, a schedule, a bot).
    Full,
    /// Only when the request goes to the origin (scheme, host, port) of this
    /// base URL, after substitution: an agent's own http tool in a run that
    /// acts for an end user. Its per-call absolute `url` elsewhere gets none.
    SameOriginAs(String),
    /// Never: a request that names a `$VAR` or `x-connection-id` is refused.
    /// A tool that came with an end user's run request, or from the model,
    /// and the `/request` proxy called with an end user's token.
    None,
}

impl SecretAccess {
    /// The access of an http tool in a run: full for the owner's own runs,
    /// none for a tool the caller or the model supplied to an end user's
    /// run, else only toward the tool's own `base_url`.
    pub fn for_http_tool(
        identity: &distri_types::RunIdentity,
        caller_supplied: bool,
        base_url: &str,
    ) -> Self {
        if !identity.is_end_user() {
            SecretAccess::Full
        } else if caller_supplied {
            SecretAccess::None
        } else {
            SecretAccess::SameOriginAs(base_url.to_string())
        }
    }
}

/// `scheme://host:port` of `url`, or `None` when it does not parse or has no host.
fn origin_of(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    parsed.host_str()?;
    Some(parsed.origin().ascii_serialization())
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

    // 2b. A caller with no access names neither; one limited to an origin
    // resolves its own base URL's variables to learn that origin.
    let allowed_origin = match access {
        SecretAccess::Full => None,
        SecretAccess::None => {
            if connection_id.is_some() || !all_vars.is_empty() {
                anyhow::bail!(SECRETS_REFUSED);
            }
            None
        }
        SecretAccess::SameOriginAs(base_url) => {
            let base_vars = extract_vars(base_url);
            let base_resolved = resolve_all(&base_vars, resolve_ctx)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            Some(origin_of(&substitute_string(base_url, &base_resolved)))
        }
    };

    // 3. Resolve variables
    let resolved = resolve_all(&all_vars, resolve_ctx)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;

    // 4. Substitute resolved values
    let url = substitute_string(&input.url, &resolved);
    if let Some(allowed) = allowed_origin {
        let uses_secrets = connection_id.is_some() || !all_vars.is_empty();
        if uses_secrets && (allowed.is_none() || origin_of(&url) != allowed) {
            anyhow::bail!(SECRETS_REFUSED);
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
    let client = reqwest::Client::new();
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
