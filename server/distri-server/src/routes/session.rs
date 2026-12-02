use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use actix_web::{web, HttpRequest, HttpResponse};
use chrono::{DateTime, Utc};
use distri_core::agent::AgentOrchestrator;
use flate2::read::GzDecoder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

#[derive(Debug, Deserialize, ToSchema, JsonSchema)]
#[schema(example = json!({"key": "user_preference", "value": {"theme": "dark"}}))]
pub struct SetValueRequest {
    pub key: String,
    pub value: Value,
    #[serde(default)]
    pub expiry: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, ToSchema, JsonSchema)]
pub struct GetValueResponse {
    pub value: Option<Value>,
}

#[derive(Debug, Serialize, ToSchema, JsonSchema)]
pub struct GetAllValuesResponse {
    pub values: HashMap<String, Value>,
}

/// `Some(response)` unless the caller may reach `session_id`'s values: a multi-tenant host decides
/// (see [`distri_shared::TenantScope`]); a session it refuses is "not found".
pub(crate) async fn refuse_unless_allowed(
    executor: &AgentOrchestrator,
    session_id: &str,
) -> Option<HttpResponse> {
    match executor.session_allowed(session_id).await {
        Ok(true) => None,
        Ok(false) => Some(HttpResponse::NotFound().json(serde_json::json!({
            "error": "Session not found"
        }))),
        Err(err) => Some(HttpResponse::InternalServerError().json(serde_json::json!({
            "error": format!("Failed to check session access: {}", err)
        }))),
    }
}

pub fn configure_session_routes(cfg: &mut web::ServiceConfig) {
    cfg.service(web::resource("").route(web::get().to(list_sessions)))
        .service(
            web::resource("/{session_id}/values")
                .route(web::get().to(get_all_values))
                .route(web::post().to(set_value)),
        )
        .service(
            web::resource("/{session_id}/values/{key}")
                .route(web::get().to(get_value))
                .route(web::delete().to(delete_value)),
        )
        .service(web::resource("/{session_id}").route(web::delete().to(clear_session)));
}

#[derive(Debug, Deserialize, ToSchema, JsonSchema)]
pub struct ListSessionsQuery {
    pub thread_id: Option<String>,
    pub task_id: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize, ToSchema, JsonSchema)]
pub struct SessionListItem {
    pub session_id: String,
    pub thread_id: String,
    pub key_count: usize,
    pub keys: Vec<String>,
    pub updated_at: Option<String>,
    pub task_ids: Vec<String>,
}

#[utoipa::path(
    get,
    path = "/v1/sessions",
    tag = "Sessions",
    params(
        ("thread_id" = Option<String>, Query, description = "Filter by thread ID"),
        ("task_id" = Option<String>, Query, description = "Filter by task ID"),
        ("limit" = Option<usize>, Query, description = "Maximum number of sessions to return"),
        ("offset" = Option<usize>, Query, description = "Offset for pagination"),
    ),
    responses(
        (status = 200, description = "List sessions", body = Vec<SessionListItem>),
        (status = 500, description = "Internal server error")
    )
)]
async fn list_sessions(
    query: web::Query<ListSessionsQuery>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    // `offset` and `limit` count the sessions this caller may reach: on a multi-tenant host some
    // of the store's sessions are someone else's, so read the store a page at a time and skip
    // and take among the visible ones, never leaving a short page behind a hidden session.
    let limit = query.limit.unwrap_or(50);
    let skip = query.offset.unwrap_or(0);
    let page_size = limit.max(50);
    let mut sessions = Vec::with_capacity(limit);
    let mut skipped = 0usize;
    let mut store_offset = 0usize;
    'pages: loop {
        let batch = match executor
            .stores
            .session_store
            .list_sessions(
                query.thread_id.as_deref(),
                Some(page_size),
                Some(store_offset),
            )
            .await
        {
            Ok(batch) => batch,
            Err(err) => {
                return HttpResponse::InternalServerError().json(serde_json::json!({
                    "error": format!("Failed to list sessions: {}", err)
                }))
            }
        };
        let batch_len = batch.len();
        store_offset += batch_len;
        for session in batch {
            match executor.session_allowed(&session.session_id).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(err) => {
                    return HttpResponse::InternalServerError().json(serde_json::json!({
                        "error": format!("Failed to check session access: {}", err)
                    }))
                }
            }
            if skipped < skip {
                skipped += 1;
                continue;
            }
            sessions.push(session);
            if sessions.len() >= limit {
                break 'pages;
            }
        }
        // A single-namespace listing is one page; a short page is the last one.
        if batch_len < page_size || query.thread_id.is_some() {
            break;
        }
    }

    let mut items = Vec::with_capacity(sessions.len());
    for session in sessions {
        let task_ids = match executor
            .stores
            .task_store
            .list_tasks(Some(&session.session_id))
            .await
        {
            Ok(tasks) => tasks.into_iter().map(|task| task.id).collect(),
            Err(_) => Vec::new(),
        };

        items.push(SessionListItem {
            session_id: session.session_id.clone(),
            thread_id: session.session_id.clone(),
            key_count: session.key_count,
            keys: session.keys,
            updated_at: session.updated_at.map(|dt| dt.to_rfc3339()),
            task_ids,
        });
    }

    if let Some(task_id) = &query.task_id {
        items.retain(|item| item.task_ids.iter().any(|id| id == task_id));
    }

    items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));

    HttpResponse::Ok().json(items)
}

#[utoipa::path(
    post,
    path = "/v1/sessions/{session_id}/values",
    tag = "Sessions",
    params(
        ("session_id" = String, Path, description = "Session ID"),
    ),
    request_body = SetValueRequest,
    responses(
        (status = 204, description = "Value set successfully"),
        (status = 400, description = "Bad request")
    )
)]
/// Set a session value. Supports gzip-compressed requests for large payloads.
async fn set_value(
    req: HttpRequest,
    path: web::Path<String>,
    body: web::Bytes,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let session_id = path.into_inner();
    if let Some(refused) = refuse_unless_allowed(&executor, &session_id).await {
        return refused;
    }

    // Check if the request body is gzip-compressed
    let is_gzipped = req
        .headers()
        .get("Content-Encoding")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("gzip"))
        .unwrap_or(false);

    // Decompress if needed
    let json_bytes = if is_gzipped {
        let mut decoder = GzDecoder::new(&body[..]);
        let mut decompressed = Vec::new();
        match decoder.read_to_end(&mut decompressed) {
            Ok(_) => {
                tracing::debug!(
                    "Decompressed session value: {} -> {} bytes",
                    body.len(),
                    decompressed.len()
                );
                decompressed
            }
            Err(e) => {
                return HttpResponse::BadRequest().json(serde_json::json!({
                    "error": format!("Failed to decompress gzip body: {}", e)
                }));
            }
        }
    } else {
        body.to_vec()
    };

    // Parse the JSON
    let set_req: SetValueRequest = match serde_json::from_slice(&json_bytes) {
        Ok(r) => r,
        Err(e) => {
            return HttpResponse::BadRequest().json(serde_json::json!({
                "error": format!("Failed to parse request JSON: {}", e)
            }));
        }
    };

    let result = if let Some(expiry) = set_req.expiry {
        executor
            .stores
            .session_store
            .set_value_with_expiry(&session_id, &set_req.key, &set_req.value, Some(expiry))
            .await
    } else {
        executor
            .stores
            .session_store
            .set_value(&session_id, &set_req.key, &set_req.value)
            .await
    };

    match result {
        Ok(()) => HttpResponse::NoContent().finish(),
        Err(err) => HttpResponse::BadRequest().json(serde_json::json!({
            "error": err.to_string()
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/sessions/{session_id}/values/{key}",
    tag = "Sessions",
    params(
        ("session_id" = String, Path, description = "Session ID"),
        ("key" = String, Path, description = "Value key"),
    ),
    responses(
        (status = 200, description = "Value retrieved", body = GetValueResponse),
        (status = 400, description = "Bad request")
    )
)]
async fn get_value(
    path: web::Path<(String, String)>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let (session_id, key) = path.into_inner();
    if let Some(refused) = refuse_unless_allowed(&executor, &session_id).await {
        return refused;
    }
    match executor
        .stores
        .session_store
        .get_value(&session_id, &key)
        .await
    {
        Ok(value) => HttpResponse::Ok().json(GetValueResponse { value }),
        Err(err) => HttpResponse::BadRequest().json(serde_json::json!({
            "error": err.to_string()
        })),
    }
}

#[utoipa::path(
    get,
    path = "/v1/sessions/{session_id}/values",
    tag = "Sessions",
    params(
        ("session_id" = String, Path, description = "Session ID"),
    ),
    responses(
        (status = 200, description = "All values retrieved", body = GetAllValuesResponse),
        (status = 400, description = "Bad request")
    )
)]
async fn get_all_values(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let session_id = path.into_inner();
    if let Some(refused) = refuse_unless_allowed(&executor, &session_id).await {
        return refused;
    }
    match executor
        .stores
        .session_store
        .get_all_values(&session_id)
        .await
    {
        Ok(values) => HttpResponse::Ok().json(GetAllValuesResponse { values }),
        Err(err) => HttpResponse::BadRequest().json(serde_json::json!({
            "error": err.to_string()
        })),
    }
}

#[utoipa::path(
    delete,
    path = "/v1/sessions/{session_id}/values/{key}",
    tag = "Sessions",
    params(
        ("session_id" = String, Path, description = "Session ID"),
        ("key" = String, Path, description = "Value key"),
    ),
    responses(
        (status = 204, description = "Value deleted"),
        (status = 400, description = "Bad request")
    )
)]
async fn delete_value(
    path: web::Path<(String, String)>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let (session_id, key) = path.into_inner();
    if let Some(refused) = refuse_unless_allowed(&executor, &session_id).await {
        return refused;
    }
    match executor
        .stores
        .session_store
        .delete_value(&session_id, &key)
        .await
    {
        Ok(()) => HttpResponse::NoContent().finish(),
        Err(err) => HttpResponse::BadRequest().json(serde_json::json!({
            "error": err.to_string()
        })),
    }
}

#[utoipa::path(
    delete,
    path = "/v1/sessions/{session_id}",
    tag = "Sessions",
    params(
        ("session_id" = String, Path, description = "Session ID"),
    ),
    responses(
        (status = 204, description = "Session cleared"),
        (status = 400, description = "Bad request")
    )
)]
async fn clear_session(
    path: web::Path<String>,
    executor: web::Data<Arc<AgentOrchestrator>>,
) -> HttpResponse {
    let session_id = path.into_inner();
    if let Some(refused) = refuse_unless_allowed(&executor, &session_id).await {
        return refused;
    }
    match executor
        .stores
        .session_store
        .clear_session(&session_id)
        .await
    {
        Ok(()) => HttpResponse::NoContent().finish(),
        Err(err) => HttpResponse::BadRequest().json(serde_json::json!({
            "error": err.to_string()
        })),
    }
}
