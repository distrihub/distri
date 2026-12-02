use crate::AgentError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::default::Default;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "lowercase", tag = "name")]
pub enum ModelProvider {
    #[serde(rename = "openai")]
    OpenAI {},
    #[serde(rename = "openai_compat")]
    OpenAICompatible {
        base_url: String,
        api_key: Option<String>,
        project_id: Option<String>,
    },
    #[serde(rename = "azure_openai")]
    AzureOpenAI {
        base_url: String,
        api_key: Option<String>,
        deployment: String,
        #[serde(default = "ModelProvider::azure_api_version")]
        api_version: String,
    },
    #[serde(rename = "anthropic")]
    Anthropic {
        #[serde(default = "ModelProvider::anthropic_base_url")]
        base_url: Option<String>,
        api_key: Option<String>,
    },
    /// Z.ai GLM coding plan — an Anthropic-compatible Messages API behind a
    /// subscription token (a "coding plan"). Same wire format as `Anthropic`
    /// (routed through `ClaudeLLMExecutor`), but a distinct identity + secret
    /// (`ZAI_API_KEY`) so it never collides with a real Anthropic key.
    #[serde(rename = "zai")]
    ZAi {
        #[serde(default = "ModelProvider::zai_base_url")]
        base_url: String,
        api_key: Option<String>,
    },
    #[serde(rename = "gemini")]
    Gemini {
        #[serde(default = "ModelProvider::gemini_base_url")]
        base_url: String,
        api_key: Option<String>,
    },
    #[serde(rename = "azure_ai_foundry")]
    AzureAiFoundry {
        /// Azure resource name (e.g. `distri-tts-resource`), **not** a URL.
        /// Every endpoint URL is derived from this — see
        /// [`ModelProvider::completion_url`] / [`ModelProvider::tts_url`].
        resource: String,
        api_key: Option<String>,
    },
    #[serde(rename = "aws_bedrock")]
    AwsBedrock {
        base_url: String,
        api_key: Option<String>,
    },
    #[serde(rename = "google_vertex")]
    GoogleVertex {
        base_url: String,
        api_key: Option<String>,
        project_id: Option<String>,
    },
    #[serde(rename = "alibaba_cloud")]
    AlibabaCloud {
        #[serde(default = "ModelProvider::alibaba_cloud_base_url")]
        base_url: String,
        api_key: Option<String>,
    },
    /// fal.ai — image-generation provider. The model id is the fal endpoint
    /// path (e.g. `fal-ai/flux/dev`); the gateway POSTs to
    /// `https://fal.run/<model_id>` with `Authorization: Key <api_key>`.
    #[serde(rename = "fal_ai")]
    FalAi { api_key: Option<String> },
}

impl Default for ModelProvider {
    fn default() -> Self {
        ModelProvider::OpenAI {}
    }
}

impl ModelProvider {
    pub fn openai_base_url() -> String {
        "https://api.openai.com/v1".to_string()
    }

    pub fn anthropic_base_url() -> Option<String> {
        None
    }

    pub fn gemini_base_url() -> String {
        "https://generativelanguage.googleapis.com/v1beta/openai".to_string()
    }

    /// Z.ai's Anthropic-compatible Messages API root (the coding-plan endpoint).
    pub fn zai_base_url() -> String {
        "https://api.z.ai/api/anthropic".to_string()
    }

    pub fn azure_api_version() -> String {
        "2024-06-01".to_string()
    }

    pub fn alibaba_cloud_base_url() -> String {
        "https://dashscope-intl.aliyuncs.com/compatible-mode/v1".to_string()
    }

    /// fal.ai sync invocation root. The full URL is
    /// `https://fal.run/<model_id>`; auth is `Authorization: Key <key>`.
    pub fn fal_ai_base_url() -> &'static str {
        "https://fal.run"
    }

    /// Mutable reference to this provider's `api_key` slot, if any.
    /// Plain OpenAI returns `None` because it uses an env var directly.
    pub fn api_key_slot_mut(&mut self) -> Option<&mut Option<String>> {
        match self {
            Self::OpenAI {} => None,
            Self::OpenAICompatible { api_key, .. }
            | Self::AzureOpenAI { api_key, .. }
            | Self::Anthropic { api_key, .. }
            | Self::ZAi { api_key, .. }
            | Self::Gemini { api_key, .. }
            | Self::AzureAiFoundry { api_key, .. }
            | Self::AwsBedrock { api_key, .. }
            | Self::GoogleVertex { api_key, .. }
            | Self::AlibabaCloud { api_key, .. }
            | Self::FalAi { api_key } => Some(api_key),
        }
    }

    /// Mutable reference to this provider's `base_url` slot when it
    /// participates in endpoint-secret hydration. Anthropic's
    /// `Option<String>` base_url is excluded — it has a default and no
    /// endpoint secret. Plain OpenAI has no base_url field.
    pub fn base_url_slot_mut(&mut self) -> Option<&mut String> {
        match self {
            // Azure AI Foundry hydrates a *resource name* (not a URL) into
            // this slot from the `AZURE_AI_FOUNDRY_RESOURCE` secret; the URL
            // is derived later via `completion_url()` / `tts_url()`.
            Self::AzureAiFoundry { resource, .. } => Some(resource),
            Self::AzureOpenAI { base_url, .. }
            | Self::AwsBedrock { base_url, .. }
            | Self::GoogleVertex { base_url, .. }
            | Self::Gemini { base_url, .. }
            | Self::OpenAICompatible { base_url, .. }
            | Self::AlibabaCloud { base_url, .. } => Some(base_url),
            // ZAi's base_url has a default and is not a hydrated secret —
            // excluded like Anthropic.
            Self::OpenAI {} | Self::Anthropic { .. } | Self::ZAi { .. } | Self::FalAi { .. } => {
                None
            }
        }
    }

    /// Returns the provider type enum for this provider.
    pub fn provider_type(&self) -> crate::models::ProviderType {
        match self {
            ModelProvider::OpenAI {} => crate::models::ProviderType::OpenAI,
            ModelProvider::OpenAICompatible { .. } => {
                crate::models::ProviderType::Custom("openai_compat".to_string())
            }
            ModelProvider::AzureOpenAI { .. } => crate::models::ProviderType::Azure,
            ModelProvider::Anthropic { .. } => crate::models::ProviderType::Anthropic,
            // Z.ai speaks the Anthropic wire format.
            ModelProvider::ZAi { .. } => crate::models::ProviderType::Anthropic,
            ModelProvider::Gemini { .. } => crate::models::ProviderType::Gemini,
            ModelProvider::AzureAiFoundry { .. } => crate::models::ProviderType::AzureAiFoundry,
            ModelProvider::AwsBedrock { .. } => crate::models::ProviderType::AwsBedrock,
            ModelProvider::GoogleVertex { .. } => crate::models::ProviderType::GoogleVertex,
            ModelProvider::AlibabaCloud { .. } => crate::models::ProviderType::AlibabaCloud,
            ModelProvider::FalAi { .. } => crate::models::ProviderType::FalAi,
        }
    }

    /// Returns the provider ID string for secret lookup and "provider/model" format.
    pub fn provider_id(&self) -> &str {
        match self {
            ModelProvider::OpenAI {} => "openai",
            ModelProvider::OpenAICompatible { .. } => "openai_compat",
            ModelProvider::AzureOpenAI { .. } => "azure_openai",
            ModelProvider::Anthropic { .. } => "anthropic",
            ModelProvider::ZAi { .. } => "zai",
            ModelProvider::Gemini { .. } => "gemini",
            ModelProvider::AzureAiFoundry { .. } => "azure_ai_foundry",
            ModelProvider::AwsBedrock { .. } => "aws_bedrock",
            ModelProvider::GoogleVertex { .. } => "google_vertex",
            ModelProvider::AlibabaCloud { .. } => "alibaba_cloud",
            ModelProvider::FalAi { .. } => "fal_ai",
        }
    }

    /// The canonical secret-store key under which this provider's API key
    /// lives.
    ///
    /// **Single source of truth.** Every layer that needs to look up or
    /// validate the API key MUST go through this method — the gateway
    /// (`ProviderClientConfig`), workspace-level resolution
    /// (`WorkspaceStore::resolve_model_settings`), and the validator
    /// (`required_secret_keys`) all rely on it. The UI's user-facing key list
    /// in `default_models.json` is kept in sync with this via a unit test.
    pub fn api_key_secret(&self) -> &'static str {
        match self {
            ModelProvider::OpenAI {} => "OPENAI_API_KEY",
            // Custom OpenAI-compatible providers all share the OPENAI_API_KEY
            // fallback; per-provider keys are passed inline on the provider
            // config, not stored in the secret store under a different name.
            ModelProvider::OpenAICompatible { .. } => "OPENAI_API_KEY",
            ModelProvider::AzureOpenAI { .. } => "AZURE_OPENAI_API_KEY",
            ModelProvider::Anthropic { .. } => "ANTHROPIC_API_KEY",
            ModelProvider::ZAi { .. } => "ZAI_API_KEY",
            ModelProvider::Gemini { .. } => "GEMINI_API_KEY",
            ModelProvider::AzureAiFoundry { .. } => "AZURE_AI_FOUNDRY_API_KEY",
            // AWS Bedrock authenticates with sigv4 — AWS_ACCESS_KEY_ID is the
            // primary key the gateway looks up; AWS_SECRET_ACCESS_KEY and
            // AWS_REGION are looked up alongside but are not "the" api_key.
            ModelProvider::AwsBedrock { .. } => "AWS_ACCESS_KEY_ID",
            ModelProvider::GoogleVertex { .. } => "GOOGLE_VERTEX_API_KEY",
            ModelProvider::AlibabaCloud { .. } => "DASHSCOPE_API_KEY",
            ModelProvider::FalAi { .. } => "FAL_KEY",
        }
    }

    /// The canonical secret-store key for this provider's endpoint URL, or
    /// `None` if the provider has a fixed endpoint baked into the variant.
    ///
    /// Only providers that require a tenant-specific endpoint (Azure, Bedrock,
    /// Vertex) return `Some`; everything else uses a default base URL.
    pub fn endpoint_secret(&self) -> Option<&'static str> {
        match self {
            ModelProvider::AzureOpenAI { .. } => Some("AZURE_OPENAI_ENDPOINT"),
            // Holds the Azure resource name, not a URL — see the variant doc.
            ModelProvider::AzureAiFoundry { .. } => Some("AZURE_AI_FOUNDRY_RESOURCE"),
            ModelProvider::AwsBedrock { .. } => Some("AWS_BEDROCK_ENDPOINT"),
            ModelProvider::GoogleVertex { .. } => Some("GOOGLE_VERTEX_ENDPOINT"),
            ModelProvider::OpenAI {}
            | ModelProvider::OpenAICompatible { .. }
            | ModelProvider::Anthropic { .. }
            | ModelProvider::ZAi { .. }
            | ModelProvider::Gemini { .. }
            | ModelProvider::AlibabaCloud { .. }
            | ModelProvider::FalAi { .. } => None,
        }
    }

    /// OpenAI-compatible API base URL for an Azure AI Foundry resource name.
    ///
    /// Azure AI Foundry exposes the OpenAI v1 API at
    /// `https://<resource>.openai.azure.com/openai/v1` — one endpoint serving
    /// chat completions and OpenAI-style audio (TTS/STT). The Foundry
    /// *project* endpoint (`*.services.ai.azure.com/api/projects/...`) is the
    /// Agents SDK surface and is deliberately not used for model calls.
    pub fn azure_ai_foundry_base_url(resource: &str) -> String {
        let r = resource.trim().trim_matches('/');
        format!("https://{r}.openai.azure.com/openai/v1")
    }

    /// Azure AI Foundry resource name, if this is that provider.
    pub fn azure_ai_foundry_resource(&self) -> Option<&str> {
        match self {
            ModelProvider::AzureAiFoundry { resource, .. } => Some(resource.as_str()),
            _ => None,
        }
    }

    /// Resolved chat-completions base URL for providers whose endpoint is
    /// *derived* from config (Azure AI Foundry) rather than user-supplied.
    /// `None` means the caller should fall back to the provider's own
    /// `base_url`/default.
    pub fn completion_url(&self) -> Option<String> {
        match self {
            ModelProvider::AzureAiFoundry { resource, .. } if !resource.trim().is_empty() => {
                Some(Self::azure_ai_foundry_base_url(resource))
            }
            _ => None,
        }
    }

    /// Resolved TTS base URL. Azure AI Foundry serves TTS on the same
    /// OpenAI-compatible endpoint as chat today; kept as a separate method so
    /// a future non-OpenAI surface (e.g. Azure Speech) changes only here.
    pub fn tts_url(&self) -> Option<String> {
        self.completion_url()
    }

    /// Resolved STT base URL — see [`ModelProvider::tts_url`].
    pub fn stt_url(&self) -> Option<String> {
        self.completion_url()
    }

    /// Resolved image-generation base URL.
    ///
    /// Azure AI Foundry exposes image generation on
    /// `https://<resource>.services.ai.azure.com/openai/v1` — a different
    /// subdomain from chat/TTS (which use `*.openai.azure.com`). The image
    /// dispatcher consults this method so a Foundry resource routes to the
    /// right host without changing the chat path.
    pub fn image_url(&self) -> Option<String> {
        match self {
            ModelProvider::AzureAiFoundry { resource, .. } if !resource.trim().is_empty() => {
                let r = resource.trim().trim_matches('/');
                Some(format!("https://{r}.services.ai.azure.com/openai/v1"))
            }
            _ => self.completion_url(),
        }
    }

    /// `(base_url, api_key)` for this provider — call after `hydrate_creds`.
    /// `base_url` is the OpenAI-compatible endpoint to probe; used by the
    /// `/providers/test` validation flow.
    pub fn resolved_endpoint(&self) -> (Option<String>, Option<String>) {
        match self {
            ModelProvider::OpenAI {} => (Some(Self::openai_base_url()), None),
            ModelProvider::AzureAiFoundry { api_key, .. } => {
                (self.completion_url(), api_key.clone())
            }
            ModelProvider::Anthropic { base_url, api_key } => (
                Some(
                    base_url
                        .clone()
                        .unwrap_or_else(|| "https://api.anthropic.com".to_string()),
                ),
                api_key.clone(),
            ),
            ModelProvider::ZAi { base_url, api_key } => (Some(base_url.clone()), api_key.clone()),
            ModelProvider::Gemini { base_url, api_key } => {
                (Some(base_url.clone()), api_key.clone())
            }
            ModelProvider::OpenAICompatible {
                base_url, api_key, ..
            } => (Some(base_url.clone()), api_key.clone()),
            ModelProvider::AlibabaCloud { base_url, api_key } => {
                (Some(base_url.clone()), api_key.clone())
            }
            ModelProvider::AzureOpenAI {
                base_url, api_key, ..
            } => (Some(base_url.clone()), api_key.clone()),
            ModelProvider::AwsBedrock { base_url, api_key } => {
                (Some(base_url.clone()), api_key.clone())
            }
            ModelProvider::GoogleVertex {
                base_url, api_key, ..
            } => (Some(base_url.clone()), api_key.clone()),
            ModelProvider::FalAi { api_key } => {
                (Some(Self::fal_ai_base_url().to_string()), api_key.clone())
            }
        }
    }

    /// Returns the required secret keys for this provider — i.e. keys that
    /// must resolve via the secret store or environment for the LLM call to
    /// succeed. If the provider has an inline `api_key` already configured on
    /// the provider variant, no secret lookup is required.
    pub fn required_secret_keys(&self) -> Vec<&'static str> {
        let api_key_present = match self {
            ModelProvider::OpenAI {} => false,
            ModelProvider::OpenAICompatible { api_key, .. }
            | ModelProvider::AzureOpenAI { api_key, .. }
            | ModelProvider::Gemini { api_key, .. }
            | ModelProvider::AzureAiFoundry { api_key, .. }
            | ModelProvider::AwsBedrock { api_key, .. }
            | ModelProvider::GoogleVertex { api_key, .. }
            | ModelProvider::AlibabaCloud { api_key, .. }
            | ModelProvider::FalAi { api_key } => api_key.is_some(),
            ModelProvider::Anthropic { api_key, .. } | ModelProvider::ZAi { api_key, .. } => {
                api_key.is_some()
            }
        };
        if api_key_present {
            vec![]
        } else {
            vec![self.api_key_secret()]
        }
    }



    /// Get the human-readable name for a provider
    pub fn display_name(&self) -> &'static str {
        match self {
            ModelProvider::OpenAI {} => "OpenAI",
            ModelProvider::OpenAICompatible { .. } => "OpenAI Compatible",
            ModelProvider::AzureOpenAI { .. } => "Azure",
            ModelProvider::Anthropic { .. } => "Anthropic",
            ModelProvider::ZAi { .. } => "Z.ai",
            ModelProvider::Gemini { .. } => "Google Gemini",
            ModelProvider::AzureAiFoundry { .. } => "Azure AI Foundry",
            ModelProvider::AwsBedrock { .. } => "AWS Bedrock",
            ModelProvider::GoogleVertex { .. } => "Google Vertex AI",
            ModelProvider::AlibabaCloud { .. } => "Alibaba Cloud",
            ModelProvider::FalAi { .. } => "fal.ai",
        }
    }

    /// OTel `gen_ai.provider.name` attribute value for this provider.
    /// Uses the semantic convention identifiers from the 2025 GenAI spec.
    pub fn otel_provider_name(&self) -> &'static str {
        match self {
            ModelProvider::OpenAI { .. } => "openai",
            ModelProvider::OpenAICompatible { .. } => "openai",
            ModelProvider::AzureOpenAI { .. } => "azure.ai.openai",
            ModelProvider::Anthropic { .. } => "anthropic",
            ModelProvider::ZAi { .. } => "zai",
            ModelProvider::Gemini { .. } => "google.gemini",
            ModelProvider::AzureAiFoundry { .. } => "azure.ai.inference",
            ModelProvider::AwsBedrock { .. } => "aws.bedrock",
            ModelProvider::GoogleVertex { .. } => "gcp.vertex_ai",
            ModelProvider::AlibabaCloud { .. } => "alibaba_cloud",
            ModelProvider::FalAi { .. } => "fal.ai",
        }
    }
}

/// Model settings configuration.
/// A `ModelSettings` always has a valid model string.
/// Use `Option<ModelSettings>` when no model is configured yet.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelSettings {
    pub model: String,
    #[serde(flatten)]
    pub inner: ModelSettingsInner,
}

/// Optional/defaultable model parameters. Split from `ModelSettings` so callers
/// can construct `ModelSettings { model: "...", ..Default::default() }` easily
/// via the `inner` field having `Default`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default)]
pub struct ModelSettingsInner {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Explicit context-window override in tokens. Leave unset to use the
    /// model catalog's advertised window for the resolved (provider, model)
    /// — see [`ModelSettings::effective_context_size`].
    #[serde(
        default,
        deserialize_with = "de_context_size",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_size: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(default = "default_model_provider")]
    pub provider: ModelProvider,
    /// Additional parameters for the agent, if any.
    #[serde(default)]
    pub parameters: Option<serde_json::Value>,
    /// The format of the response, if specified.
    #[serde(default)]
    pub response_format: Option<serde_json::Value>,
    /// Which OpenAI-family API format to use (auto-detected by default).
    /// Only relevant for OpenAI, OpenAI-compatible, and Azure OpenAI providers.
    #[serde(default, skip_serializing_if = "is_default_api_format")]
    pub api_format: OpenAiApiFormat,
}

/// What a request says about its model: [`ModelSettings`] where the model may
/// be left out, because the caller wants the default and only sets options on
/// top of it (temperature, provider options). [`ModelSettings`] itself always
/// has a model, so this is what crosses the wire and [`Self::resolve`] turns it
/// into one.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ModelSettingsOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(flatten)]
    pub inner: ModelSettingsInner,
}

impl ModelSettingsOverride {
    /// The settings to run on: this merged onto `base` by the rules of
    /// [`ModelSettings::merge`], or on its own when there is no base.
    /// `None` when neither names a model (an empty model names none).
    pub fn resolve(&self, base: Option<&ModelSettings>) -> Option<ModelSettings> {
        let settings = ModelSettings {
            model: self.model.clone().unwrap_or_default(),
            inner: self.inner.clone(),
        };
        match base {
            Some(base) => base.merge(&settings),
            None => (!settings.model.is_empty()).then_some(settings),
        }
    }
}

impl ModelSettings {
    /// Create a new `ModelSettings` with the given model and default inner settings.
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            inner: ModelSettingsInner::default(),
        }
    }



    /// Parse a "provider/model" string (e.g. "anthropic/claude-sonnet-4") into ModelSettings.
    /// Returns None if the format is invalid.
    /// For custom providers (prefixed with "custom_"), returns an OpenAICompatible provider
    /// with empty base_url/api_key — the caller must fill these from secrets/config.
    /// Parse "provider/model" string into ModelSettings.
    /// Returns Err with a descriptive message if the provider is not recognized.
    /// Returns Ok(None) if the input is empty or has no slash.
    pub fn from_provider_model_str(s: &str) -> Result<Option<Self>, String> {
        let Some((provider_str, model_id)) = s.split_once('/') else {
            return Ok(None);
        };
        if model_id.is_empty() {
            return Ok(None);
        }
        let provider = match provider_str {
            "openai" => ModelProvider::OpenAI {},
            "anthropic" => ModelProvider::Anthropic {
                base_url: None,
                api_key: None,
            },
            "zai" => ModelProvider::ZAi {
                base_url: ModelProvider::zai_base_url(),
                api_key: None,
            },
            "azure_openai" | "azure" => ModelProvider::AzureOpenAI {
                base_url: String::new(),
                api_key: None,
                deployment: model_id.to_string(),
                api_version: ModelProvider::azure_api_version(),
            },
            "gemini" => ModelProvider::Gemini {
                base_url: ModelProvider::gemini_base_url(),
                api_key: None,
            },
            "azure_ai_foundry" => ModelProvider::AzureAiFoundry {
                resource: String::new(),
                api_key: None,
            },
            "aws_bedrock" => ModelProvider::AwsBedrock {
                base_url: String::new(),
                api_key: None,
            },
            "google_vertex" => ModelProvider::GoogleVertex {
                base_url: String::new(),
                api_key: None,
                project_id: None,
            },
            "alibaba_cloud" => ModelProvider::AlibabaCloud {
                base_url: ModelProvider::alibaba_cloud_base_url(),
                api_key: None,
            },
            "fal_ai" => ModelProvider::FalAi { api_key: None },
            _ if provider_str.starts_with("custom_") => ModelProvider::OpenAICompatible {
                base_url: String::new(),
                api_key: None,
                project_id: None,
            },
            // Unknown provider — error out instead of silently falling
            // through to OpenAI-compatible. The previous behaviour
            // (silent fallback) caused agent definitions like
            // `model = "azure_foundry/gpt-5.4"` to typo'd → resolve to
            // a generic OpenAI-compatible client and silently load the
            // workspace's default provider's credentials, with no
            // signal to the caller that their agent's model pin was
            // ignored.
            _ => {
                return Err(format!(
                    "unknown model provider prefix '{provider_str}' in '{s}'. \
                     Recognised prefixes: openai, anthropic, zai, azure_openai, \
                     azure (alias for azure_openai), gemini, azure_ai_foundry, \
                     aws_bedrock, google_vertex, alibaba_cloud, fal_ai, custom_*. \
                     Pass just the model name with no slash to use the \
                     workspace's default provider."
                ));
            }
        };
        Ok(Some(Self {
            model: model_id.to_string(),
            inner: ModelSettingsInner {
                provider,
                ..Default::default()
            },
        }))
    }

    /// Merge base (workspace) model settings with agent/request-level overrides.
    ///
    /// Provider resolution:
    /// - If the override explicitly sets a provider (not the default OpenAI),
    ///   the override's provider and model are used.
    /// - If only the base has a non-default provider and the override uses default
    ///   OpenAI, the base's provider AND model win — the override's bare model name
    ///   is ignored because it may not exist on the base provider.
    /// - Otherwise, the override's model wins if non-empty.
    ///
    /// Scalar fields (temperature, max_tokens, etc.) use override if present, else base.
    ///
    /// Returns `None` if the final model string is empty.
    pub fn merge(&self, override_settings: &ModelSettings) -> Option<ModelSettings> {
        let default_provider = ModelProvider::OpenAI {};
        let override_has_explicit_provider =
            std::mem::discriminant(&override_settings.inner.provider)
                != std::mem::discriminant(&default_provider);
        let base_has_explicit_provider = std::mem::discriminant(&self.inner.provider)
            != std::mem::discriminant(&default_provider);

        let (provider, model) = if override_has_explicit_provider {
            // Override explicitly set a provider — use override's provider and model.
            let model = if !override_settings.model.is_empty() {
                override_settings.model.clone()
            } else {
                self.model.clone()
            };
            (override_settings.inner.provider.clone(), model)
        } else if base_has_explicit_provider {
            // Base uses a non-default provider and override didn't specify one — use
            // base's provider AND model to avoid mismatching model names.
            let model = if !self.model.is_empty() {
                self.model.clone()
            } else if !override_settings.model.is_empty() {
                override_settings.model.clone()
            } else {
                String::new()
            };
            (self.inner.provider.clone(), model)
        } else {
            // Both use default OpenAI — override model can win.
            let model = if !override_settings.model.is_empty() {
                override_settings.model.clone()
            } else {
                self.model.clone()
            };
            (self.inner.provider.clone(), model)
        };

        if model.is_empty() {
            return None;
        }

        Some(ModelSettings {
            model,
            inner: ModelSettingsInner {
                temperature: override_settings
                    .inner
                    .temperature
                    .or(self.inner.temperature),
                max_tokens: override_settings.inner.max_tokens.or(self.inner.max_tokens),
                context_size: override_settings
                    .inner
                    .context_size
                    .or(self.inner.context_size),
                top_p: override_settings.inner.top_p.or(self.inner.top_p),
                frequency_penalty: override_settings
                    .inner
                    .frequency_penalty
                    .or(self.inner.frequency_penalty),
                presence_penalty: override_settings
                    .inner
                    .presence_penalty
                    .or(self.inner.presence_penalty),
                provider,
                parameters: if override_settings.inner.parameters.is_some() {
                    override_settings.inner.parameters.clone()
                } else {
                    self.inner.parameters.clone()
                },
                response_format: if override_settings.inner.response_format.is_some() {
                    override_settings.inner.response_format.clone()
                } else {
                    self.inner.response_format.clone()
                },
                api_format: if override_settings.inner.api_format != OpenAiApiFormat::Auto {
                    override_settings.inner.api_format.clone()
                } else {
                    self.inner.api_format.clone()
                },
            },
        })
    }
}



/// Which OpenAI-family API format to use when talking to the LLM.
///
/// - `Auto` (default): Auto-detects from the model name. Codex models use Responses API,
///   everything else uses Chat Completions.
/// - `Completions`: Forces the Chat Completions API (`/v1/chat/completions`)
/// - `Responses`: Forces the Responses API (`/v1/responses`)
///
/// Most OpenAI models (GPT-4o, GPT-4.1, GPT-5, o1, etc.) support both APIs.
/// Codex models (`codex-*`, `*-codex`) are Responses API only.
/// OpenAI recommends the Responses API for new projects (better caching, reasoning).
///
/// Can be set at the model_settings level in agent definitions:
/// ```toml
/// [model_settings]
/// model = "codex-mini-latest"
/// api_format = "responses"  # or "completions" or "auto"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiApiFormat {
    /// Auto-detect based on model name (codex models → Responses, everything else → Completions)
    #[default]
    Auto,
    /// Chat Completions API (`/v1/chat/completions`)
    Completions,
    /// Responses API (`/v1/responses`) — required for Codex models, recommended for new projects
    Responses,
}

impl OpenAiApiFormat {
    /// Resolve the effective format given a model name.
    /// When `Auto`, inspects the model name to decide.
    pub fn resolve(&self, model: &str) -> ResolvedOpenAiApiFormat {
        match self {
            OpenAiApiFormat::Completions => ResolvedOpenAiApiFormat::Completions,
            OpenAiApiFormat::Responses => ResolvedOpenAiApiFormat::Responses,
            OpenAiApiFormat::Auto => {
                if Self::model_requires_responses_api(model) {
                    ResolvedOpenAiApiFormat::Responses
                } else {
                    ResolvedOpenAiApiFormat::Completions
                }
            }
        }
    }

    /// Heuristic: models that require the Responses API.
    ///
    /// These models return errors on /v1/chat/completions and MUST use /v1/responses:
    /// - Astra: gpt-6-astra and dated snapshots (function tools require Responses).
    /// - Codex models: codex-mini-latest, gpt-5.1-codex, gpt-5.3-codex, etc.
    /// - Pro models: gpt-5-pro, gpt-5.2-pro, gpt-5.4-pro, o3-pro
    /// - Deep research models: o3-deep-research, o4-mini-deep-research
    fn model_requires_responses_api(model: &str) -> bool {
        let m = model.to_lowercase();
        let astra = m == "gpt-6-astra"
            || m.strip_prefix("gpt-6-astra-").is_some_and(|date| {
                date.len() == 10
                    && date.bytes().enumerate().all(|(i, b)| {
                        if i == 4 || i == 7 {
                            b == b'-'
                        } else {
                            b.is_ascii_digit()
                        }
                    })
            });
        // Codex models (codex-*, *-codex, */codex*)
        astra || m.starts_with("codex")
            || m.ends_with("-codex")
            || m.contains("/codex")
            // Pro models (*-pro) — require multi-turn interactions only Responses supports
            || m.ends_with("-pro")
            // Deep research models (*-deep-research)
            || m.ends_with("-deep-research")
    }
}

/// Defines the secret requirements for a provider
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderSecretDefinition {
    /// Provider identifier (e.g., "openai", "anthropic")
    pub id: String,
    /// Human-readable label
    pub label: String,
    /// List of required secret keys with metadata
    pub keys: Vec<SecretKeyDefinition>,
    /// Coarse UI grouping, e.g. `"coding_plan"` for Z.ai. `None` for ordinary
    /// API-key providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// Models grouped by provider, with configuration status
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderModels {
    /// Provider identifier
    pub provider_id: String,
    /// Human-readable provider name
    pub provider_label: String,
    /// Available models for this provider
    pub models: Vec<crate::models::Model>,
}

pub fn default_model_provider() -> ModelProvider {
    ModelProvider::OpenAI {}
}

/// Last-resort context window when neither an explicit override nor a
/// catalog entry for the model exists.
pub fn default_context_size() -> u32 {
    20000
}

/// `context_size` was a plain `u32` with a serde default of 20000 for years,
/// so every stored config has `"context_size": 20000` baked in whether or
/// not anyone chose it — the value never carried intent. Deserialize that
/// legacy default (and 0) as "unset" so the model catalog's real window can
/// take over; a deliberate cap goes in the agent-level `context_size` field
/// or any value other than 20000.
pub fn de_context_size<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<u32>::deserialize(deserializer)?;
    Ok(v.filter(|&s| s > 0 && s != 20000))
}

pub fn is_default_api_format(f: &OpenAiApiFormat) -> bool {
    *f == OpenAiApiFormat::Auto
}



/// Resolved (non-Auto) API format
#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedOpenAiApiFormat {
    Completions,
    Responses,
}

/// Defines a single secret key requirement
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretKeyDefinition {
    /// The environment variable / secret store key (e.g., "OPENAI_API_KEY")
    pub key: String,
    /// Human-readable label
    pub label: String,
    /// Placeholder for UI input
    #[serde(default)]
    pub placeholder: String,
    /// Whether this secret is required (vs optional)
    #[serde(default = "default_required")]
    pub required: bool,
    /// Whether this field contains sensitive data (masked in UI, stored encrypted).
    /// Defaults to true. Set to false for non-sensitive config like URLs, project IDs.
    #[serde(default = "default_sensitive")]
    pub sensitive: bool,
    /// When set, the UI renders this field as a resource segment embedded in
    /// the URL template (`{}` marks the editable segment), showing the full
    /// endpoint read-only around it. Azure AI Foundry uses this: the user
    /// edits only the resource name and that is all we store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_template: Option<String>,
}



pub fn default_required() -> bool {
    true
}

pub fn default_sensitive() -> bool {
    true
}



impl From<crate::models::ProviderKeyDefinition> for SecretKeyDefinition {
    fn from(k: crate::models::ProviderKeyDefinition) -> Self {
        SecretKeyDefinition {
            key: k.key,
            label: k.label,
            placeholder: k.placeholder,
            required: k.required,
            sensitive: k.sensitive,
            url_template: k.url_template,
        }
    }
}



/// Combined provider definition used in default_models.json.
/// Merges secret key definitions and well-known models into one entry per provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefaultProviderEntry {
    pub id: String,
    pub label: String,
    pub keys: Vec<SecretKeyDefinition>,
    pub models: Vec<crate::models::Model>,
    /// Optional per-provider override of `/v1/providers/test`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<crate::models::ProviderTestConfig>,
    /// Coarse grouping for the UI, e.g. `"coding_plan"` for Z.ai.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DefaultModelsFile {
    providers: Vec<DefaultProviderEntry>,
}

fn load_default_providers() -> &'static [DefaultProviderEntry] {
    use std::sync::OnceLock;
    static PROVIDERS: OnceLock<Vec<DefaultProviderEntry>> = OnceLock::new();
    PROVIDERS.get_or_init(|| {
        let json = include_str!("default_models.json");
        let file: DefaultModelsFile =
            serde_json::from_str(json).expect("Failed to parse default_models.json");
        file.providers
    })
}

impl From<crate::models::ModelProviderDefinition> for DefaultProviderEntry {
    fn from(d: crate::models::ModelProviderDefinition) -> Self {
        let models = d
            .models
            .into_iter()
            .map(|mut m| {
                // Config sources may omit `name`; backfill it from `id` so
                // the catalog never surfaces a blank label.
                if m.name.trim().is_empty() {
                    m.name = m.id.clone();
                }
                m
            })
            .collect();
        DefaultProviderEntry {
            id: d.id,
            label: d.label,
            keys: d.keys.into_iter().map(SecretKeyDefinition::from).collect(),
            models,
            test: d.test,
            category: d.category,
        }
    }
}

/// Look up the provider-test override for a registered provider. The
/// `/v1/providers/test` handler calls this and falls back to its default
/// `GET /models` probe when `None` is returned. Reads from the merged
/// layered registry (built-in basics + deployment extensions).
pub fn lookup_provider_test_config(provider_id: &str) -> Option<crate::models::ProviderTestConfig> {
    merged_providers()
        .into_iter()
        .find(|p| p.id == provider_id)
        .and_then(|p| p.test)
}

/// Provider/model definitions contributed by a deployment, layered on top of
/// the built-in basics in `default_models.json`. Populated once at startup —
/// the OSS server folds in `distri.yaml`, the cloud folds in its own config
/// file. See [`register_provider_extensions`].
static PROVIDER_EXTENSIONS: std::sync::OnceLock<Vec<DefaultProviderEntry>> =
    std::sync::OnceLock::new();

/// Register deployment-owned provider/model definitions — layer 2 of the
/// provider registry. Call once, at process startup, before any
/// provider/model catalog is served.
///
/// An extension whose `id` matches a built-in provider overrides it; a new
/// `id` is appended. Calling more than once logs a warning and keeps the
/// first registration.
pub fn register_provider_extensions(extensions: Vec<crate::models::ModelProviderDefinition>) {
    let entries: Vec<DefaultProviderEntry> = extensions
        .into_iter()
        .map(DefaultProviderEntry::from)
        .collect();
    let count = entries.len();
    if PROVIDER_EXTENSIONS.set(entries).is_err() {
        tracing::warn!("provider extensions already registered; ignoring {count} new entries");
    } else {
        tracing::info!("registered {count} provider extension(s)");
    }
}

/// Built-in providers plus any registered extensions — the full layered
/// registry, lowest-to-highest precedence.
fn merged_providers() -> Vec<DefaultProviderEntry> {
    let extensions = PROVIDER_EXTENSIONS.get().map(Vec::as_slice).unwrap_or(&[]);
    merge_provider_layers(load_default_providers(), extensions)
}

/// The layered provider registry viewed as a [`crate::models::ModelLookup`].
struct RegistryModelLookup;

impl crate::models::ModelLookup for RegistryModelLookup {
    fn model(&self, provider_id: &str, model_id: &str) -> Option<crate::models::Model> {
        merged_providers()
            .into_iter()
            .find(|p| p.id == provider_id)?
            .models
            .into_iter()
            .find(|m| m.id == model_id)
    }

    fn find_model(&self, model_id: &str) -> Option<crate::models::Model> {
        merged_providers()
            .into_iter()
            .flat_map(|p| p.models)
            .find(|m| m.id == model_id)
    }
}

/// The process-wide model catalog: built-in `default_models.json` layered
/// with the extensions a deployment registered at startup. This is how any
/// component that knows a `(provider, model)` pair asks for the model's
/// metadata — context window, pricing, capability — instead of hardcoding
/// per-model constants.
pub fn model_lookup() -> &'static dyn crate::models::ModelLookup {
    static LOOKUP: RegistryModelLookup = RegistryModelLookup;
    &LOOKUP
}

/// Methods of [`ModelProvider`] that read the provider registry; they stay here, the type is in distri-types.
pub trait ModelProviderExt {
    /// Returns all provider secret definitions — the built-in basics from
    /// `default_models.json` merged with any registered extensions.
    fn all_provider_definitions() -> Vec<ProviderSecretDefinition>;
    /// Returns the well-known models grouped by provider — the built-in
    /// basics from `default_models.json` merged with registered extensions.
    fn well_known_models() -> Vec<ProviderModels>;
}
impl ModelProviderExt for ModelProvider {
    fn all_provider_definitions() -> Vec<ProviderSecretDefinition> {
        merged_providers()
            .into_iter()
            .map(|p| ProviderSecretDefinition {
                id: p.id,
                label: p.label,
                keys: p.keys,
                category: p.category,
            })
            .collect()
    }
    fn well_known_models() -> Vec<ProviderModels> {
        merged_providers()
            .into_iter()
            .filter(|p| !p.models.is_empty())
            .map(|p| ProviderModels {
                provider_id: p.id,
                provider_label: p.label,
                models: p.models,
            })
            .collect()
    }
}



/// Merge built-in providers with extension providers — extensions override
/// built-ins by `id`, new ids are appended. Pure: no global state.
pub fn merge_provider_layers(
    builtin: &[DefaultProviderEntry],
    extensions: &[DefaultProviderEntry],
) -> Vec<DefaultProviderEntry> {
    let mut merged: Vec<DefaultProviderEntry> = builtin.to_vec();
    for ext in extensions {
        match merged.iter_mut().find(|p| p.id == ext.id) {
            Some(slot) => *slot = ext.clone(),
            None => merged.push(ext.clone()),
        }
    }
    merged
}
