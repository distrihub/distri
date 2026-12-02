#[allow(unused_imports)]
pub use distri_types::decision::*;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Route boundary mapping. Caller mistakes are 400; a provider rejecting the
/// request itself (too many options for that model, bad schema) is 422; a
/// provider rate limit is 503; any other upstream failure is 502 with the
/// provider's message; a secret-store failure is an internal error.
impl From<DecisionError> for crate::ApiError {
    fn from(err: DecisionError) -> Self {
        use crate::ApiError;
        match err {
            DecisionError::InvalidModel(_)
            | DecisionError::InvalidRequest(_)
            | DecisionError::UnknownProvider(_)
            | DecisionError::MissingSecret { .. }
            | DecisionError::ProviderLookup { .. } => ApiError::BadRequest(err.to_string()),
            DecisionError::Provider {
                status: 400 | 422, ..
            } => ApiError::Unprocessable(err.to_string()),
            DecisionError::Provider { status: 429, .. } => {
                ApiError::ServiceUnavailable(err.to_string())
            }
            DecisionError::Provider { .. }
            | DecisionError::Transport(_)
            | DecisionError::Decode(_) => ApiError::BadGateway(err.to_string()),
            DecisionError::Store(_) => ApiError::Internal(anyhow::anyhow!(err.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TypeSafe API reference request example, plus a choice and a score.
    const DOCS_REQUEST: &str = r#"{
        "model": "typesafe/jev-latest",
        "state": "Help! My payouts have been failing for 3 days.",
        "questions": {
            "is_urgent": {"type": "noul", "instructions": "Does this convey urgency?",
                          "criteria": {"true": "Explicitly time-sensitive", "false": "No urgency expressed"}},
            "route": {"type": "choice", "instructions": "Which team?",
                      "criteria": {"technical": null, "billing": "Payouts, invoices", "sales": null}},
            "anger": {"type": "score", "instructions": "How angry?",
                      "criteria": ["Calm", "Frustrated", "Very angry"]}
        }
    }"#;

    /// TypeSafe API reference answer examples.
    const DOCS_RESPONSE: &str = r#"{
        "model": "jev-1.13.0",
        "answers": {
            "is_urgent": {"type": "noul", "noul": 0.95},
            "route": {"type": "choice", "choice": "billing",
                      "probabilities": {"billing": 0.88, "technical": 0.12, "sales": 0.0}, "confidence": 0.81},
            "anger": {"type": "score", "score": 1.05,
                      "legend": {"0": "Calm", "1": "Frustrated", "2": "Very angry"},
                      "probabilities": {"0": 0.0, "1": 0.95, "2": 0.05}, "confidence": 0.92}
        },
        "usage": {"input_tokens": 41, "output_tokens": 0}
    }"#;

    #[test]
    fn docs_request_round_trips_preserving_order() {
        let req: DecisionRequest = serde_json::from_str(DOCS_REQUEST).unwrap();
        assert_eq!(
            req.questions.keys().collect::<Vec<_>>(),
            ["is_urgent", "route", "anger"]
        );
        let DecisionQuestion::Choice { criteria, .. } = &req.questions["route"] else {
            panic!("route should be a choice");
        };
        assert_eq!(
            criteria.keys().collect::<Vec<_>>(),
            ["technical", "billing", "sales"]
        );
        assert_eq!(criteria["technical"], None);
        let DecisionQuestion::Noul { criteria, .. } = &req.questions["is_urgent"] else {
            panic!("is_urgent should be a noul");
        };
        assert_eq!(
            criteria.as_ref().unwrap().yes.as_deref(),
            Some("Explicitly time-sensitive")
        );

        let back: DecisionRequest =
            serde_json::from_value(serde_json::to_value(&req).unwrap()).unwrap();
        assert_eq!(back, req);
        req.validate().unwrap();
    }

    #[test]
    fn docs_response_deserializes_every_answer_type() {
        let res: DecisionResponse = serde_json::from_str(DOCS_RESPONSE).unwrap();
        assert_eq!(res.usage.input_tokens, 41);
        assert!(matches!(res.answers["is_urgent"], DecisionAnswer::Noul { noul } if noul == 0.95));
        let DecisionAnswer::Choice {
            choice,
            probabilities,
            ..
        } = &res.answers["route"]
        else {
            panic!("route should be a choice answer");
        };
        assert_eq!(choice, "billing");
        assert_eq!(
            probabilities.keys().next().map(String::as_str),
            Some("billing")
        );
        let DecisionAnswer::Score { legend, .. } = &res.answers["anger"] else {
            panic!("anger should be a score answer");
        };
        assert_eq!(legend["1"], "Frustrated");
    }

    #[test]
    fn structured_state_and_missing_usage_are_accepted() {
        let req: DecisionRequest = serde_json::from_str(
            r#"{"model": "local/kev", "state": {"channel": "telegram", "text": "hi"},
                "questions": {"q": {"type": "noul", "instructions": "Greeting?"}}}"#,
        )
        .unwrap();
        assert!(matches!(req.state, DecisionContent::Structured(_)));
        req.validate().unwrap();

        let res: DecisionResponse =
            serde_json::from_str(r#"{"model": "m", "answers": {}}"#).unwrap();
        assert_eq!(res.usage, DecisionUsage::default());
    }

    fn request(questions: serde_json::Value) -> DecisionRequest {
        serde_json::from_value(serde_json::json!({
            "model": "typesafe/jev-latest", "state": "s", "questions": questions
        }))
        .unwrap()
    }

    #[test]
    fn validate_enforces_typesafe_limits() {
        assert!(request(serde_json::json!({})).validate().is_err());
        assert!(
            request(
                serde_json::json!({"q": {"type": "choice", "instructions": "i", "criteria": {}}})
            )
            .validate()
            .is_err()
        );
        let too_many: serde_json::Map<String, serde_json::Value> = (0..=MAX_CHOICE_OPTIONS)
            .map(|i| (format!("o{i}"), serde_json::Value::Null))
            .collect();
        assert!(request(serde_json::json!({"q": {"type": "choice", "instructions": "i", "criteria": too_many}}))
            .validate()
            .is_err());
        assert!(request(serde_json::json!({"q": {"type": "score", "instructions": "i", "criteria": ["only"]}}))
            .validate()
            .is_err());
        let eleven: Vec<String> = (0..11).map(|i| i.to_string()).collect();
        assert!(
            request(
                serde_json::json!({"q": {"type": "score", "instructions": "i", "criteria": eleven}})
            )
            .validate()
            .is_err()
        );
        request(serde_json::json!({"q": {"type": "score", "instructions": "i", "criteria": ["lo", "hi"]}}))
            .validate()
            .unwrap();
    }

    #[test]
    fn model_string_splits_on_first_slash_only() {
        let mut req = request(serde_json::json!({"q": {"type": "noul", "instructions": "i"}}));
        req.model = "aimlapi/typesafe/jev".into();
        assert_eq!(
            req.provider_and_model().unwrap(),
            ("aimlapi", "typesafe/jev")
        );
        for bad in ["jev-latest", "/jev", "typesafe/"] {
            req.model = bad.into();
            assert!(
                matches!(req.validate(), Err(DecisionError::InvalidModel(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn provider_endpoints() {
        assert_eq!(
            DecisionProviderKind::from_id("typesafe"),
            Some(DecisionProviderKind::Typesafe)
        );
        assert_eq!(DecisionProviderKind::from_id("my_llama"), None);
        let workers = DecisionProviderKind::WorkersAi;
        assert_eq!(workers.base_url(None), None);
        assert_eq!(
            workers.endpoint_url(&workers.base_url(Some("acc123")).unwrap(), "clef-flash"),
            "https://api.cloudflare.com/client/v4/accounts/acc123/ai/run/@cf/cloudflare/clef-flash"
        );
        let generic = DecisionProviderKind::SystemOne;
        assert_eq!(DecisionProviderKind::from_id("decisions"), Some(generic));
        assert!(!generic.api_key_required());
        assert_eq!(generic.base_url(Some("  ")), None);
        assert_eq!(
            generic.endpoint_url(
                &generic
                    .base_url(Some("https://decisions-dev.distri.dev/v1/"))
                    .unwrap(),
                "kev"
            ),
            "https://decisions-dev.distri.dev/v1/systemone"
        );
        assert_eq!(
            DecisionProviderKind::Aimlapi
                .endpoint_url("https://api.aimlapi.com/v1", "typesafe/jev"),
            "https://api.aimlapi.com/v1/decisions"
        );
        assert_eq!(
            DecisionProviderKind::WorkersAi.wire(),
            DecisionWire::CloudflareEnvelope
        );
        assert_eq!(
            systemone_url("http://127.0.0.1:8080/v1/"),
            "http://127.0.0.1:8080/v1/systemone"
        );
    }

    #[test]
    fn errors_map_to_api_statuses() {
        let status = |e: DecisionError| crate::ApiError::from(e).status();
        assert_eq!(status(DecisionError::InvalidModel("x".into())), 400);
        assert_eq!(
            status(DecisionError::MissingSecret {
                provider: "TypeSafe".into(),
                secret: "TYPESAFE_API_KEY"
            }),
            400
        );
        assert_eq!(
            status(DecisionError::Provider {
                status: 422,
                body: String::new()
            }),
            422
        );
        assert_eq!(
            status(DecisionError::Provider {
                status: 429,
                body: String::new()
            }),
            503
        );
        assert_eq!(
            status(DecisionError::Provider {
                status: 401,
                body: String::new()
            }),
            502
        );
        assert_eq!(status(DecisionError::Transport("down".into())), 502);
        assert_eq!(status(DecisionError::Store("db".into())), 500);
    }
}
