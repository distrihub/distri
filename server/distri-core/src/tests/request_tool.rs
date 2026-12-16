use crate::tools::resolve::{
    extract_vars, extract_vars_from_value, resolve_all, substitute_string, substitute_value,
    ResolveContext,
};
use chrono::Utc;
use distri_types::stores::{NewSecret, SecretRecord, SecretStore};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

// ── InMemorySecretStore ────────────────────────────────────────

struct InMemorySecretStore {
    secrets: HashMap<String, String>,
    /// A secret's allowed hosts (T7145); a secret not here has none (`None`).
    hosts: HashMap<String, Vec<String>>,
}

impl InMemorySecretStore {
    fn new(secrets: HashMap<String, String>) -> Self {
        Self {
            secrets,
            hosts: HashMap::new(),
        }
    }
}

#[async_trait::async_trait]
impl SecretStore for InMemorySecretStore {
    async fn list(&self) -> anyhow::Result<Vec<SecretRecord>> {
        unimplemented!()
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<SecretRecord>> {
        Ok(self.secrets.get(key).map(|value| SecretRecord {
            id: key.to_string(),
            key: key.to_string(),
            value: value.clone(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            allowed_hosts: self.hosts.get(key).cloned(),
        }))
    }

    async fn create(&self, _secret: NewSecret) -> anyhow::Result<SecretRecord> {
        unimplemented!()
    }

    async fn update(&self, _key: &str, _value: &str) -> anyhow::Result<SecretRecord> {
        unimplemented!()
    }

    async fn delete(&self, _key: &str) -> anyhow::Result<()> {
        unimplemented!()
    }
}

// ── extract_vars tests ─────────────────────────────────────────

#[test]
fn extract_vars_single() {
    let vars = extract_vars("Bearer $API_KEY");
    assert_eq!(vars, vec!["API_KEY"]);
}

#[test]
fn extract_vars_multiple() {
    let vars = extract_vars("$HOST:$PORT/path?key=$API_KEY");
    assert_eq!(vars, vec!["HOST", "PORT", "API_KEY"]);
}

#[test]
fn extract_vars_none() {
    let vars = extract_vars("no variables here");
    assert!(vars.is_empty());
}

#[test]
fn extract_vars_ignores_lowercase() {
    let vars = extract_vars("$lowercase $UPPER");
    assert_eq!(vars, vec!["UPPER"]);
}

// ── extract_vars_from_value tests ──────────────────────────────

#[test]
fn extract_vars_from_value_nested() {
    let value = json!({
        "url": "https://$HOST/api",
        "headers": {
            "Authorization": "Bearer $API_KEY"
        },
        "body": {
            "items": ["$ITEM_ID", "literal"]
        },
        "count": 42
    });
    let vars = extract_vars_from_value(&value);
    assert_eq!(vars, vec!["API_KEY", "HOST", "ITEM_ID"]);
}

#[test]
fn extract_vars_from_value_deduplicates() {
    let value = json!({
        "a": "$TOKEN",
        "b": "$TOKEN"
    });
    let vars = extract_vars_from_value(&value);
    assert_eq!(vars, vec!["TOKEN"]);
}

// ── resolve_all tests ──────────────────────────────────────────

#[tokio::test]
async fn resolve_all_from_env_vars() {
    let ctx = ResolveContext {
        env_vars: HashMap::from([("API_KEY".into(), "key123".into())]),
        secret_store: None,
    };
    let resolved = resolve_all(&["API_KEY".into()], &ctx).await.unwrap();
    assert_eq!(resolved.get("API_KEY").unwrap(), "key123");
}

#[tokio::test]
async fn resolve_all_from_secrets() {
    let store =
        InMemorySecretStore::new(HashMap::from([("DB_PASSWORD".into(), "secret123".into())]));
    let ctx = ResolveContext {
        env_vars: HashMap::new(),
        secret_store: Some(Arc::new(store)),
    };
    let resolved = resolve_all(&["DB_PASSWORD".into()], &ctx).await.unwrap();
    assert_eq!(resolved.get("DB_PASSWORD").unwrap(), "secret123");
}

#[tokio::test]
async fn resolve_all_env_var_priority_over_secret() {
    let store = InMemorySecretStore::new(HashMap::from([("TOKEN".into(), "from_secret".into())]));
    let ctx = ResolveContext {
        env_vars: HashMap::from([("TOKEN".into(), "from_env".into())]),
        secret_store: Some(Arc::new(store)),
    };
    let resolved = resolve_all(&["TOKEN".into()], &ctx).await.unwrap();
    assert_eq!(resolved.get("TOKEN").unwrap(), "from_env");
}

#[tokio::test]
async fn resolve_all_unresolved_error() {
    let ctx = ResolveContext {
        env_vars: HashMap::new(),
        secret_store: None,
    };
    let err = resolve_all(&["MISSING_VAR".into()], &ctx)
        .await
        .unwrap_err();
    assert_eq!(err, "unresolved variable: $MISSING_VAR");
}

// ── substitute_string tests ────────────────────────────────────

#[test]
fn substitute_string_replaces_vars() {
    let resolved = HashMap::from([
        ("HOST".into(), "example.com".into()),
        ("PORT".into(), "8080".into()),
    ]);
    let result = substitute_string("https://$HOST:$PORT/api", &resolved);
    assert_eq!(result, "https://example.com:8080/api");
}

#[test]
fn substitute_string_leaves_unresolved() {
    let resolved = HashMap::from([("HOST".into(), "example.com".into())]);
    let result = substitute_string("$HOST/$UNKNOWN", &resolved);
    assert_eq!(result, "example.com/$UNKNOWN");
}

// ── substitute_value tests ─────────────────────────────────────

#[test]
fn substitute_value_nested_json() {
    let resolved = HashMap::from([
        ("API_KEY".into(), "key123".into()),
        ("HOST".into(), "api.example.com".into()),
    ]);
    let input = json!({
        "url": "https://$HOST/v1",
        "headers": {
            "Authorization": "Bearer $API_KEY"
        },
        "count": 5,
        "tags": ["$HOST", "literal"]
    });

    let result = substitute_value(&input, &resolved);

    assert_eq!(result["url"], "https://api.example.com/v1");
    assert_eq!(result["headers"]["Authorization"], "Bearer key123");
    assert_eq!(result["count"], 5);
    assert_eq!(result["tags"][0], "api.example.com");
    assert_eq!(result["tags"][1], "literal");
}

// ═══════════════════════════════════════════════════════════════
// Integration tests for execute_http_request with wiremock
// ═══════════════════════════════════════════════════════════════

use crate::tools::request::{execute_http_request, SecretAccess};
use distri_types::http_request::{HttpMethod, HttpRequestInput};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Build a ResolveContext with env vars, an in-memory secret store,
/// and an optional token fetcher.
fn make_resolve_context(
    env_vars: HashMap<String, String>,
    secrets: Vec<(&str, &str)>,
) -> ResolveContext {
    let secret_map: HashMap<String, String> = secrets
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    let secret_store: Option<Arc<dyn SecretStore>> = if secret_map.is_empty() {
        None
    } else {
        Some(Arc::new(InMemorySecretStore::new(secret_map)))
    };

    ResolveContext {
        env_vars,
        secret_store,
    }
}

// ── Integration tests ──────────────────────────────────────────

#[tokio::test]
async fn test_request_tool_success_json() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/api/items"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_json(json!({"items": [1, 2, 3]})),
        )
        .mount(&server)
        .await;

    let ctx = make_resolve_context(HashMap::new(), vec![]);
    let input = HttpRequestInput {
        url: format!("{}/api/items", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::new(),
        body: None,
    };

    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap();

    assert!(result.ok);
    assert_eq!(result.status, 200);
    assert_eq!(result.body["items"], json!([1, 2, 3]));
    assert!(result.headers["content-type"].contains("application/json"));
}

#[tokio::test]
async fn test_request_tool_error_response() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/items"))
        .respond_with(
            ResponseTemplate::new(400)
                .insert_header("content-type", "application/json")
                .set_body_json(json!({"error": "Invalid input", "code": "VALIDATION"})),
        )
        .mount(&server)
        .await;

    let ctx = make_resolve_context(HashMap::new(), vec![]);
    let input = HttpRequestInput {
        url: format!("{}/api/items", server.uri()),
        method: HttpMethod::POST,
        headers: HashMap::new(),
        body: Some(json!({"name": "test"})),
    };

    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap();

    assert!(!result.ok);
    assert_eq!(result.status, 400);
    assert_eq!(result.body["error"], "Invalid input");
    assert_eq!(result.body["code"], "VALIDATION");
}

#[tokio::test]
async fn test_request_tool_non_json_response() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/error"))
        .respond_with(
            ResponseTemplate::new(500)
                .insert_header("content-type", "text/html")
                .set_body_string("<html>Internal Server Error</html>"),
        )
        .mount(&server)
        .await;

    let ctx = make_resolve_context(HashMap::new(), vec![]);
    let input = HttpRequestInput {
        url: format!("{}/error", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::new(),
        body: None,
    };

    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap();

    assert!(!result.ok);
    assert_eq!(result.status, 500);
    assert!(result
        .body
        .as_str()
        .unwrap()
        .contains("Internal Server Error"));
}

#[tokio::test]
async fn test_request_tool_unresolved_var_errors() {
    let ctx = make_resolve_context(HashMap::new(), vec![]);
    let input = HttpRequestInput {
        url: "https://example.com/api".to_string(),
        method: HttpMethod::GET,
        headers: HashMap::from([(
            "Authorization".to_string(),
            "Bearer $MISSING_TOKEN".to_string(),
        )]),
        body: None,
    };

    let err = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap_err();

    let msg = format!("{}", err);
    assert!(
        msg.contains("MISSING_TOKEN"),
        "error should mention the var name, got: {}",
        msg
    );
}

#[tokio::test]
async fn test_request_tool_secret_resolution() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/secure"))
        .and(header("Authorization", "Bearer secret-key-123"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_json(json!({"authenticated": true})),
        )
        .mount(&server)
        .await;

    let ctx = make_resolve_context(HashMap::new(), vec![("API_KEY", "secret-key-123")]);

    let input = HttpRequestInput {
        url: format!("{}/secure", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::from([("Authorization".to_string(), "Bearer $API_KEY".to_string())]),
        body: None,
    };

    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap();

    assert!(result.ok);
    assert_eq!(result.status, 200);
    assert_eq!(result.body["authenticated"], true);
}

#[tokio::test]
async fn test_request_tool_env_var_priority_over_secret() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/priority"))
        .and(header("Authorization", "Bearer from-env"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_json(json!({"source": "env"})),
        )
        .mount(&server)
        .await;

    let ctx = make_resolve_context(
        HashMap::from([("API_KEY".to_string(), "from-env".to_string())]),
        vec![("API_KEY", "from-secret")],
    );

    let input = HttpRequestInput {
        url: format!("{}/priority", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::from([("Authorization".to_string(), "Bearer $API_KEY".to_string())]),
        body: None,
    };

    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap();

    assert!(result.ok);
    assert_eq!(result.status, 200);
}

// NOTE: connection_id test removed — resolve_connection_token now requires
// real InitializedStores with ConnectionStore + ConnectionTokenStore.
// Integration tests for connection token resolution belong in Step 5.

#[tokio::test]
async fn test_request_tool_no_vars_plain_url() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/plain"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_json(json!({"hello": "world"})),
        )
        .mount(&server)
        .await;

    let ctx = make_resolve_context(HashMap::new(), vec![]);
    let input = HttpRequestInput {
        url: format!("{}/plain", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::new(),
        body: None,
    };

    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap();

    assert!(result.ok);
    assert_eq!(result.status, 200);
    assert_eq!(result.body["hello"], "world");
}

#[tokio::test]
async fn test_request_tool_plain_text_response_not_parsed_as_json() {
    let server = MockServer::start().await;

    // Response is valid JSON string but content-type is text/plain — should NOT parse
    Mock::given(method("GET"))
        .and(path("/text"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/plain")
                .set_body_string(r#"{"this": "is text not json"}"#),
        )
        .mount(&server)
        .await;

    let ctx = make_resolve_context(HashMap::new(), vec![]);
    let input = HttpRequestInput {
        url: format!("{}/text", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::new(),
        body: None,
    };

    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap();

    assert!(result.ok);
    assert_eq!(result.status, 200);
    // Body is a string, not parsed JSON object
    assert!(result.body.is_string());
    assert!(result.body.as_str().unwrap().contains("is text not json"));
}

#[tokio::test]
async fn test_request_tool_response_headers_filtered() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/headers"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .insert_header("x-request-id", "req-abc-123")
                .insert_header("x-powered-by", "should-be-filtered")
                .insert_header("cache-control", "should-be-filtered")
                .set_body_json(json!({"ok": true})),
        )
        .mount(&server)
        .await;

    let ctx = make_resolve_context(HashMap::new(), vec![]);
    let input = HttpRequestInput {
        url: format!("{}/headers", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::new(),
        body: None,
    };

    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .unwrap();

    // Useful headers included
    assert!(result.headers.get("content-type").is_some());
    assert_eq!(result.headers["x-request-id"], "req-abc-123");
    // Noise headers filtered out
    assert!(result.headers.get("x-powered-by").is_none());
    assert!(result.headers.get("cache-control").is_none());
}

// ── Allowed hosts (T7145) ──────────────────────────────────────
// Host matching itself is tested in `distri_types::secret_hosts`.

use crate::tools::request::Limits;

fn hosts(list: &[&str]) -> Vec<String> {
    list.iter().map(|h| h.to_string()).collect()
}

/// A context whose one secret `API_KEY` may go only to `allowed`.
fn bound_context(allowed: Vec<String>) -> ResolveContext {
    let mut store = InMemorySecretStore::new(HashMap::from([(
        "API_KEY".to_string(),
        "secret-key-123".to_string(),
    )]));
    store.hosts.insert("API_KEY".to_string(), allowed);
    ResolveContext {
        env_vars: HashMap::new(),
        secret_store: Some(Arc::new(store)),
    }
}

/// Every access refuses a host-bound secret toward a host not in its list,
/// before anything is sent.
#[tokio::test]
async fn a_secret_bound_to_hosts_is_refused_elsewhere_whoever_asks() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let url = format!("{}/secure", server.uri());
    let limited = SecretAccess::Limited(Limits {
        base_url: server.uri(),
        vars: vec!["API_KEY".to_string()],
        connection: None,
        pinned: false,
    });
    // The mock server's own host is listed, but it is http: still refused.
    // (An https host not in the list is refused below, before any connect.)
    for allowed in [hosts(&["crm.example.com"]), hosts(&[]), hosts(&["127.0.0.1"])] {
        for access in [SecretAccess::Full, limited.clone()] {
            for input in [
                HttpRequestInput {
                    url: url.clone(),
                    method: HttpMethod::GET,
                    headers: HashMap::from([(
                        "Authorization".to_string(),
                        "Bearer $API_KEY".to_string(),
                    )]),
                    body: None,
                },
                HttpRequestInput {
                    url: format!("{url}?key=$API_KEY"),
                    method: HttpMethod::GET,
                    headers: HashMap::new(),
                    body: None,
                },
                HttpRequestInput {
                    url: url.clone(),
                    method: HttpMethod::POST,
                    headers: HashMap::new(),
                    body: Some(json!({"token": "$API_KEY"})),
                },
            ] {
                let err = execute_http_request(&input, &bound_context(allowed.clone()), None, &access)
                    .await
                    .expect_err("refused");
                let msg = err.to_string();
                assert!(msg.starts_with("This secret ($API_KEY) can"), "{msg}");
                assert!(msg.contains("Ask an admin to allow"), "{msg}");
                assert!(!msg.contains("secret-key-123"), "{msg}");
            }
        }
    }
}

/// A run env var of the same name is the caller's own value, not the secret:
/// no host check applies to it.
#[tokio::test]
async fn an_env_var_is_not_bound_by_a_secrets_hosts() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header("Authorization", "Bearer from-env"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let mut ctx = bound_context(hosts(&[]));
    ctx.env_vars
        .insert("API_KEY".to_string(), "from-env".to_string());
    let input = HttpRequestInput {
        url: format!("{}/secure", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::from([("Authorization".to_string(), "Bearer $API_KEY".to_string())]),
        body: None,
    };
    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .expect("sent");
    assert_eq!(result.status, 200);
}

/// An https URL to a host not in the list is refused before anything is
/// sent (no connection is tried: the host does not exist).
#[tokio::test]
async fn an_https_host_not_in_the_list_is_refused() {
    let input = HttpRequestInput {
        url: "https://unlisted.invalid/x".to_string(),
        method: HttpMethod::GET,
        headers: HashMap::from([("Authorization".to_string(), "Bearer $API_KEY".to_string())]),
        body: None,
    };
    let err = execute_http_request(
        &input,
        &bound_context(hosts(&["crm.example.com"])),
        None,
        &SecretAccess::Full,
    )
    .await
    .expect_err("refused");
    assert_eq!(
        err.to_string(),
        "This secret ($API_KEY) can only be sent to: crm.example.com. Ask an admin to allow unlisted.invalid."
    );
}

/// A secret in the URL's host is refused without the refusal (or the log)
/// showing the host it would have made.
#[tokio::test]
async fn a_secret_in_the_host_is_never_shown_by_the_refusal() {
    for url in ["https://$API_KEY.example/x", "https://api.$API_KEY/x"] {
        let input = HttpRequestInput {
            url: url.to_string(),
            method: HttpMethod::GET,
            headers: HashMap::new(),
            body: None,
        };
        let err = execute_http_request(
            &input,
            &bound_context(hosts(&["crm.example.com"])),
            None,
            &SecretAccess::Full,
        )
        .await
        .expect_err("refused");
        let msg = err.to_string();
        assert!(!msg.to_lowercase().contains("secret-key-123"), "{msg}");
        assert!(msg.ends_with("Ask an admin to allow the host this request names."), "{msg}");
    }
}

/// An `http://` entry lets the secret go to that host over plain http.
#[tokio::test]
async fn an_http_entry_lets_the_secret_go_over_http() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header("Authorization", "Bearer secret-key-123"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let addr = server.address();
    let input = HttpRequestInput {
        url: format!("{}/x", server.uri()),
        method: HttpMethod::GET,
        headers: HashMap::from([("Authorization".to_string(), "Bearer $API_KEY".to_string())]),
        body: None,
    };
    let ctx = bound_context(vec![format!("http://{}:{}", addr.ip(), addr.port())]);
    let result = execute_http_request(&input, &ctx, None, &SecretAccess::Full)
        .await
        .expect("sent");
    assert_eq!(result.status, 200);
}

/// T7145: an LLM client whose settings carry no key reads the stored one
/// through `SecretResolver::resolve_provider_key`, under the same rule as
/// `hydrate_creds`: never toward an endpoint off the key's list.
#[tokio::test]
async fn a_clients_own_provider_key_lookup_keeps_to_the_keys_hosts() {
    use distri_types::ModelProvider;
    let mut store = InMemorySecretStore::new(HashMap::from([(
        "OPENAI_API_KEY".to_string(),
        "sk-stored-value".to_string(),
    )]));
    store
        .hosts
        .insert("OPENAI_API_KEY".to_string(), vec!["llm.example".to_string()]);
    let resolver = crate::secrets::SecretResolver::new(Some(Arc::new(store)));
    let at = |url: &str| ModelProvider::OpenAICompatible {
        base_url: url.to_string(),
        api_key: None,
        project_id: None,
    };

    let err = resolver
        .resolve_provider_key(&at("https://elsewhere.example/v1"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("Ask an admin to allow elsewhere.example"), "{err}");
    assert!(!err.contains("sk-stored-value"), "the refusal never shows the value");

    assert_eq!(
        resolver
            .resolve_provider_key(&at("https://llm.example/v1"))
            .await
            .unwrap(),
        "sk-stored-value"
    );
    // The provider's own endpoint needs no list.
    assert_eq!(
        resolver.resolve_provider_key(&ModelProvider::OpenAI {}).await.unwrap(),
        "sk-stored-value"
    );
}
