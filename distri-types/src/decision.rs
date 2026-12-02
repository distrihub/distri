//! Typed decisions — the TypeSafe "System One" wire format.
//!
//! A decision model answers typed questions about a `state` and returns a
//! probability distribution per question instead of generated text. The wire
//! shape is TypeSafe's `POST /v1/systemone` (<https://docs.typesafe.ai/api>),
//! which is also served by OpenRouter, AI/ML API, Cloudflare Workers AI (Clef)
//! and stock llama.cpp `llama-server` ≥ b11361 (Kev, Laya, Clef, …).
//!
//! Option order is meaningful (score levels, legend order, answer order), so
//! every keyed collection here is an [`IndexMap`].

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Most options a `choice` question may carry (TypeSafe API limit).
pub const MAX_CHOICE_OPTIONS: usize = 255;
/// Fewest levels a `score` question may carry.
pub const MIN_SCORE_LEVELS: usize = 2;
/// Most levels a `score` question may carry.
pub const MAX_SCORE_LEVELS: usize = 10;

/// `POST /v1/decisions` request body — identical to TypeSafe's
/// `/v1/systemone` body, with `model` in Distri's `"provider/model"` form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct DecisionRequest {
    /// `"provider/model"`, e.g. `"typesafe/jev-latest"` or `"my_llama/kev"`.
    /// Providers receive only the part after the first `/`.
    pub model: String,
    pub state: DecisionContent,
    pub questions: IndexMap<String, DecisionQuestion>,
}

/// User content the model reads: plain text, or structured data that the
/// model renders as key/value lines. Distri never inspects inside it — it is
/// a message body, not a configuration shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(untagged)]
pub enum DecisionContent {
    Text(String),
    Structured(serde_json::Value),
}

impl From<&str> for DecisionContent {
    fn from(s: &str) -> Self {
        Self::Text(s.to_string())
    }
}

impl From<String> for DecisionContent {
    fn from(s: String) -> Self {
        Self::Text(s)
    }
}

/// One typed question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionQuestion {
    /// Pick one option. `criteria` maps option key → optional description.
    Choice {
        instructions: DecisionContent,
        criteria: IndexMap<String, Option<String>>,
    },
    /// Place on an ordered scale. `criteria` lists level descriptions,
    /// lowest first.
    Score {
        instructions: DecisionContent,
        criteria: Vec<String>,
    },
    /// Yes/no. The answer is the probability of yes.
    Noul {
        instructions: DecisionContent,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        criteria: Option<NoulCriteria>,
    },
}

/// Optional descriptions of what "yes" and "no" mean for a noul question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct NoulCriteria {
    #[serde(rename = "true", default, skip_serializing_if = "Option::is_none")]
    pub yes: Option<String>,
    #[serde(rename = "false", default, skip_serializing_if = "Option::is_none")]
    pub no: Option<String>,
}

/// `POST /v1/decisions` response body — TypeSafe's `/v1/systemone` response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, ToSchema)]
pub struct DecisionResponse {
    /// The model that answered, as the provider reports it.
    pub model: String,
    pub answers: IndexMap<String, DecisionAnswer>,
    #[serde(default)]
    pub usage: DecisionUsage,
}

/// One answer, keyed in [`DecisionResponse::answers`] by its question id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionAnswer {
    Choice {
        choice: String,
        probabilities: IndexMap<String, f64>,
        confidence: f64,
    },
    Score {
        /// Probability-weighted level index (0 = lowest level).
        score: f64,
        /// Level index (as a string) → level description.
        #[serde(default)]
        legend: IndexMap<String, String>,
        probabilities: IndexMap<String, f64>,
        confidence: f64,
    },
    Noul {
        /// Probability of yes, 0..=1.
        noul: f64,
    },
}

/// Token usage. Decision models generate nothing, so `output_tokens` is 0
/// for every provider seen so far.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, ToSchema,
)]
pub struct DecisionUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

impl DecisionRequest {
    /// `(provider_id, provider_model)` split of [`Self::model`].
    pub fn provider_and_model(&self) -> Result<(&str, &str), DecisionError> {
        self.model
            .split_once('/')
            .filter(|(p, m)| !p.is_empty() && !m.is_empty())
            .ok_or_else(|| DecisionError::InvalidModel(self.model.clone()))
    }

    /// Check the TypeSafe API limits before dispatch, so every provider —
    /// hosted or local — rejects a malformed request with the same error.
    pub fn validate(&self) -> Result<(), DecisionError> {
        self.provider_and_model()?;
        if self.questions.is_empty() {
            return Err(DecisionError::InvalidRequest(
                "questions must contain at least one question".into(),
            ));
        }
        for (id, question) in &self.questions {
            if id.trim().is_empty() {
                return Err(DecisionError::InvalidRequest(
                    "question ids cannot be empty".into(),
                ));
            }
            match question {
                DecisionQuestion::Choice { criteria, .. } => {
                    if criteria.is_empty() || criteria.len() > MAX_CHOICE_OPTIONS {
                        return Err(DecisionError::InvalidRequest(format!(
                            "question '{id}': choice needs 1 to {MAX_CHOICE_OPTIONS} options, got {}",
                            criteria.len()
                        )));
                    }
                }
                DecisionQuestion::Score { criteria, .. } => {
                    if !(MIN_SCORE_LEVELS..=MAX_SCORE_LEVELS).contains(&criteria.len()) {
                        return Err(DecisionError::InvalidRequest(format!(
                            "question '{id}': score needs {MIN_SCORE_LEVELS} to {MAX_SCORE_LEVELS} levels, got {}",
                            criteria.len()
                        )));
                    }
                }
                DecisionQuestion::Noul { .. } => {}
            }
        }
        Ok(())
    }
}

/// Built-in decision providers. They all speak one wire format, the TypeSafe
/// System One API, at different addresses:
///
/// - [`Self::SystemOne`] is the generic **`decisions`** provider: any System One
///   endpoint at a configured `DECISIONS_BASE_URL` (llama.cpp `llama-server`
///   >= b11361 serving Kev/Laya/Clef, TypeSafe, OpenRouter, …), with an optional
///   > `DECISIONS_API_KEY`. Its settings are edited like any other provider's.
/// - The rest are presets for hosted endpoints whose address is known, or
///   whose path/envelope differs (AI/ML API, Workers AI).
///
/// A `custom_*` provider id is resolved through the workspace's custom
/// providers instead, for a second System One endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionProviderKind {
    /// TypeSafe — Jev.
    Typesafe,
    /// OpenRouter's System One endpoint.
    Openrouter,
    /// AI/ML API's `/v1/decisions`.
    Aimlapi,
    /// Cloudflare Workers AI — Clef / Clef-flash.
    WorkersAi,
    /// A self-hosted llama.cpp `llama-server` serving a decision model
    /// (Kev, Laya, Clef, …) at `DECISIONS_BASE_URL`.
    SystemOne,
}

/// How a provider's HTTP response wraps the [`DecisionResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionWire {
    /// The body is the response.
    Systemone,
    /// Cloudflare v4 envelope: `{ "result": <response>, "success", "errors" }`.
    CloudflareEnvelope,
}

impl DecisionProviderKind {
    pub const ALL: [Self; 5] = [
        Self::Typesafe,
        Self::Openrouter,
        Self::Aimlapi,
        Self::WorkersAi,
        Self::SystemOne,
    ];

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }

    pub fn id(&self) -> &'static str {
        match self {
            Self::Typesafe => "typesafe",
            Self::Openrouter => "openrouter",
            Self::Aimlapi => "aimlapi",
            Self::WorkersAi => "workers_ai",
            Self::SystemOne => "decisions",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Typesafe => "TypeSafe",
            Self::Openrouter => "OpenRouter",
            Self::Aimlapi => "AI/ML API",
            Self::WorkersAi => "Cloudflare Workers AI",
            Self::SystemOne => "Decisions",
        }
    }

    /// Provider setting holding the bearer token.
    pub fn api_key_secret(&self) -> &'static str {
        match self {
            Self::Typesafe => "TYPESAFE_API_KEY",
            Self::Openrouter => "OPENROUTER_API_KEY",
            Self::Aimlapi => "AIMLAPI_API_KEY",
            Self::WorkersAi => "CLOUDFLARE_API_TOKEN",
            Self::SystemOne => "DECISIONS_API_KEY",
        }
    }

    /// Whether a call without the key is a configuration error. A generic
    /// System One endpoint (e.g. a llama-server without `--api-key`) may be open.
    pub fn api_key_required(&self) -> bool {
        !matches!(self, Self::SystemOne)
    }

    /// Provider setting the base URL is built from, if any: the Workers AI
    /// account id, or the generic provider's `DECISIONS_BASE_URL`.
    pub fn base_url_secret(&self) -> Option<&'static str> {
        match self {
            Self::WorkersAi => Some("CLOUDFLARE_ACCOUNT_ID"),
            Self::SystemOne => Some("DECISIONS_BASE_URL"),
            _ => None,
        }
    }

    /// Base URL; `setting` is the value of [`Self::base_url_secret`]. `None`
    /// when the provider needs a setting that is missing.
    pub fn base_url(&self, setting: Option<&str>) -> Option<String> {
        let setting = setting.map(str::trim).filter(|s| !s.is_empty());
        match self {
            Self::Typesafe => Some("https://api.typesafe.ai/v1".into()),
            Self::Openrouter => Some("https://openrouter.ai/api/v1".into()),
            Self::Aimlapi => Some("https://api.aimlapi.com/v1".into()),
            Self::WorkersAi => setting.map(|account| {
                format!("https://api.cloudflare.com/client/v4/accounts/{account}/ai")
            }),
            Self::SystemOne => setting.map(|url| url.trim_end_matches('/').to_string()),
        }
    }

    /// Endpoint for `model` under `base_url`.
    pub fn endpoint_url(&self, base_url: &str, model: &str) -> String {
        let base = base_url.trim_end_matches('/');
        match self {
            Self::Aimlapi => format!("{base}/decisions"),
            Self::WorkersAi => format!("{base}/run/@cf/cloudflare/{model}"),
            Self::Typesafe | Self::Openrouter | Self::SystemOne => systemone_url(base),
        }
    }

    pub fn wire(&self) -> DecisionWire {
        match self {
            Self::WorkersAi => DecisionWire::CloudflareEnvelope,
            _ => DecisionWire::Systemone,
        }
    }
}

/// System One endpoint under a custom provider's `base_url`. Custom providers
/// store an OpenAI-style base (`http://host:8080/v1`), so the path is
/// appended, not replaced.
pub fn systemone_url(base_url: &str) -> String {
    format!("{}/systemone", base_url.trim_end_matches('/'))
}

#[derive(Debug, thiserror::Error)]
pub enum DecisionError {
    #[error("model must be in 'provider/model' form (e.g. 'typesafe/jev-latest'), got '{0}'")]
    InvalidModel(String),
    #[error("invalid decision request: {0}")]
    InvalidRequest(String),
    #[error(
        "unknown decision provider '{0}': use typesafe, openrouter, aimlapi, workers_ai, \
         or a custom_* provider whose base_url serves /systemone"
    )]
    UnknownProvider(String),
    #[error("custom provider '{provider}' could not be resolved: {reason}")]
    ProviderLookup { provider: String, reason: String },
    #[error("reading decision provider secrets failed: {0}")]
    Store(String),
    #[error("{provider} is not configured. Set {secret} in Settings > Secrets.")]
    MissingSecret {
        provider: String,
        secret: &'static str,
    },
    #[error("decision provider returned HTTP {status}: {body}")]
    Provider { status: u16, body: String },
    #[error("decision provider unreachable: {0}")]
    Transport(String),
    #[error("decision provider returned an unreadable response: {0}")]
    Decode(String),
}
