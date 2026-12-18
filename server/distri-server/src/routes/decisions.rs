//! `POST /v1/decisions` — typed decisions (TypeSafe System One wire format).
//!
//! Thin: decode the typed request, hand it to
//! [`distri_core::decision_service::DecisionService`], render the typed
//! response or the [`ApiError`] the service error maps to.

use std::sync::{Arc, LazyLock};

use actix_web::{web, HttpMessage, HttpResponse};
use distri_core::agent::AgentOrchestrator;
use distri_core::decision_service::DecisionService;
use distri_types::decision::DecisionRequest;
use distri_types::stores::ProviderStore;
use distri_types::ApiError;

use crate::routes_catalog::Route;

/// One connection pool for every decision call. Endpoints may come from a
/// workspace's settings: public addresses only (T69).
static HTTP_CLIENT: LazyLock<distri_core::net_guard::GuardedClient> =
    LazyLock::new(|| distri_core::net_guard::Guard::current().client());

pub fn configure_decision_routes(cfg: &mut web::ServiceConfig) {
    cfg.service(web::resource(Route::Decisions.path()).route(web::post().to(decide)));
}

#[utoipa::path(
    post,
    path = "/v1/decisions",
    tag = "Decisions",
    responses(
        (status = 200, description = "Typed answers, one per question (TypeSafe /v1/systemone response)"),
        (status = 400, description = "Malformed request, unknown provider, or missing provider secret"),
        (status = 422, description = "The provider rejected the request"),
        (status = 502, description = "The provider failed or was unreachable"),
    )
)]
pub async fn decide(
    executor: web::Data<Arc<AgentOrchestrator>>,
    http_request: actix_web::HttpRequest,
    // The same workspace-scoped store `/v1/providers` uses: the standalone
    // server registers its settings-backed store, the cloud its `PgProviderStore`.
    provider_store: Option<web::Data<Arc<dyn ProviderStore>>>,
    payload: web::Json<DecisionRequest>,
) -> Result<HttpResponse, ApiError> {
    let secret_store = executor
        .stores
        .secret_store
        .clone()
        .ok_or_else(|| ApiError::ServiceUnavailable("secret store is not configured".into()))?;
    let service = DecisionService::new(
        HTTP_CLIENT.clone(),
        secret_store,
        provider_store.map(|store| store.get_ref().clone()),
    );

    let req = payload.into_inner();

    // One usage record per decision call, like every other LLM call: the
    // caller's budgets are checked first, and the provider's usage is
    // recorded whether the call succeeds or fails.
    let (user_id, workspace_id) = http_request
        .extensions()
        .get::<crate::context::UserContext>()
        .map(|c| (c.user_id(), c.workspace_id()))
        .unwrap_or_else(|| ("anonymous".to_string(), None));
    let ctx = distri_core::agent::ExecutorContext {
        user_id,
        workspace_id,
        agent_id: "decision".to_string(),
        thread_id: String::new(),
        task_id: String::new(),
        orchestrator: Some(executor.get_ref().clone()),
        caller: http_request
            .extensions()
            .get::<distri_types::RequestCaller>()
            .cloned(),
        ..Default::default()
    };
    let (provider, model) = req
        .model
        .split_once('/')
        .unwrap_or(("", req.model.as_str()));
    let recorder = distri_core::llm_call::LlmCallRecorder::begin(
        Arc::new(ctx),
        model,
        provider,
        false,
        "decision",
        &distri_core::decision_service::decision_messages(&req),
        Vec::new(),
    )
    .await
    .map_err(|e| ApiError::TooManyRequests(e.to_string()))?;
    let res = match service.decide(&req).await {
        Ok(res) => {
            recorder
                .finish_ok(Some(distri_core::llm_call::ProviderUsage {
                    input_tokens: res.usage.input_tokens,
                    output_tokens: res.usage.output_tokens,
                    ..Default::default()
                }))
                .await;
            res
        }
        Err(e) => {
            tracing::warn!(model = %req.model, error = %e, "decision failed");
            recorder.finish_err(&e, None).await;
            return Err(e.into());
        }
    };
    tracing::info!(
        model = %req.model,
        questions = req.questions.len(),
        input_tokens = res.usage.input_tokens,
        "decision answered"
    );
    Ok(HttpResponse::Ok().json(res))
}
