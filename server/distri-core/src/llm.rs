use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Mask an API key for safe logging: first 8 chars + "***".
pub fn mask_key(key: &str) -> String {
    if key.len() <= 8 {
        "***".to_string()
    } else {
        format!("{}***", &key[..8])
    }
}

/// The provider's usage report of a chat completion, with the cached and
/// reasoning counts its details carry.
pub(crate) fn chat_provider_usage(
    u: &async_openai::types::chat::CompletionUsage,
) -> crate::llm_call::ProviderUsage {
    crate::llm_call::ProviderUsage {
        input_tokens: u.prompt_tokens as u64,
        output_tokens: u.completion_tokens as u64,
        cached_tokens: u
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            .unwrap_or(0) as u64,
        cache_creation_tokens: 0,
        reasoning_tokens: u
            .completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens)
            .unwrap_or(0) as u64,
    }
}

/// Format provider info for logging without leaking full API keys.
pub fn provider_label(ms: &distri_types::ModelSettings) -> String {
    let variant = std::mem::discriminant(&ms.inner.provider);
    let name = match &ms.inner.provider {
        distri_types::ModelProvider::OpenAI {} => "OpenAI",
        distri_types::ModelProvider::Anthropic { .. } => "Anthropic",
        distri_types::ModelProvider::ZAi { .. } => "ZAi",
        distri_types::ModelProvider::AzureOpenAI { .. } => "AzureOpenAI",
        distri_types::ModelProvider::Gemini { .. } => "Gemini",
        distri_types::ModelProvider::AzureAiFoundry { .. } => "AzureAiFoundry",
        distri_types::ModelProvider::AwsBedrock { .. } => "AwsBedrock",
        distri_types::ModelProvider::GoogleVertex { .. } => "GoogleVertex",
        distri_types::ModelProvider::OpenAICompatible { .. } => "OpenAICompatible",
        distri_types::ModelProvider::AlibabaCloud { .. } => "AlibabaCloud",
        distri_types::ModelProvider::FalAi { .. } => "FalAi",
    };
    // Suppress unused warning — variant is used indirectly via name match above
    let _ = variant;
    name.to_string()
}

/// Format provider + masked key for error messages.
pub fn provider_error_label(ms: &distri_types::ModelSettings) -> String {
    let label = provider_label(ms);
    let pcc = crate::provider_config::ProviderClientConfig::from(&ms.inner.provider);
    format!(
        "{}(base_url={}, has_key={})",
        label,
        pcc.base_url,
        !pcc.inline_api_key.unwrap_or_default().is_empty() || pcc.api_key_secret != ""
    )
}

use crate::{
    agent::{log::ModelLogger, AgentEventType, ExecutorContext},
    gateway_config::GatewayConfig,
    tools::Tool,
    types::{Message, MessageRole, ModelProvider, Part, ToolCall},
    AgentError,
};
use async_openai::{
    types::chat::{
        ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
        ChatCompletionRequestAssistantMessageArgs, ChatCompletionRequestDeveloperMessageArgs,
        ChatCompletionRequestMessage, ChatCompletionRequestMessageContentPartImage,
        ChatCompletionRequestMessageContentPartText, ChatCompletionRequestSystemMessageArgs,
        ChatCompletionRequestToolMessage, ChatCompletionRequestToolMessageContent,
        ChatCompletionRequestUserMessageArgs, ChatCompletionRequestUserMessageContentPart,
        CreateChatCompletionRequest, CreateChatCompletionResponse,
        CreateChatCompletionStreamResponse, ImageUrl, ResponseFormatJsonSchema, Role,
    },
    Client,
};
use distri_parsers::{StreamParseResult, ToolCallParser};
use distri_types::{FileType, LlmDefinition, ToolCallFormat};
use futures::{Stream, StreamExt};
use serde_json::{Map, Value};
use tokio::sync::RwLock;
use tracing::Instrument as _;

#[derive(Debug)]
pub struct StreamResult {
    pub finish_reason: async_openai::types::chat::FinishReason,
    pub tool_calls: Vec<ToolCall>,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct LLMResponse {
    pub finish_reason: async_openai::types::chat::FinishReason,
    pub tool_calls: Vec<ToolCall>,
    pub content: String,
    pub usage: Option<distri_types::TokenUsage>,
}

#[async_trait::async_trait]
pub trait LLMExecutorTrait: Send + Sync + std::fmt::Debug {
    async fn execute(&self, messages: &[Message]) -> Result<LLMResponse, AgentError>;
    async fn execute_stream(
        &self,
        messages: &[Message],
        context: Arc<ExecutorContext>,
    ) -> Result<StreamResult, AgentError>;
}
#[derive(Debug)]
pub struct LLMExecutor {
    llm_def: LlmDefinition,
    tools: Vec<Arc<dyn Tool>>,
    model_logger: ModelLogger,
    context: Arc<ExecutorContext>,
    additional_headers: Option<HashMap<String, String>>,
    label: Option<String>,
    format: ToolCallFormat,
}

pub const MAX_RETRIES: i32 = 3;
pub const DEFAULT_MODEL: &str = "gpt-4.1-mini";

fn build_openai_file_part(
    file: &FileType,
) -> Option<async_openai::types::chat::ChatCompletionRequestUserMessageContentPart> {
    use async_openai::types::chat::ChatCompletionRequestMessageContentPartFile;
    let (file_data, filename) = match file {
        FileType::Bytes { bytes, name, .. } => (Some(bytes.clone()), name.clone()),
        FileType::Url { .. } => return None,
    };

    // FileObject has private fields with no Builder/setter in async-openai 0.32.x;
    // construct it via JSON. Shape: { file_data?: String, file_id?: String, filename?: String }.
    let mut obj = serde_json::Map::new();
    if let Some(d) = file_data {
        obj.insert("file_data".to_string(), serde_json::Value::String(d));
    }
    if let Some(n) = filename {
        obj.insert("filename".to_string(), serde_json::Value::String(n));
    }
    let file_obj: async_openai::types::chat::FileObject =
        serde_json::from_value(serde_json::Value::Object(obj))
            .expect("hand-constructed FileObject JSON should always deserialize");

    Some(
        async_openai::types::chat::ChatCompletionRequestUserMessageContentPart::File(
            ChatCompletionRequestMessageContentPartFile { file: file_obj },
        ),
    )
}

fn file_breadcrumb(file: &FileType) -> String {
    let url_hint = match file {
        FileType::Url { url, .. } => format!(" {}", url),
        FileType::Bytes { .. } => String::new(),
    };
    format!(
        "[File: {} ({}){}]",
        file.name().unwrap_or("<file>"),
        file.mime_type(),
        url_hint
    )
}

impl LLMExecutor {
    /// Static method to extract thoughts from content

    pub fn new(
        llm_def: LlmDefinition,
        tools: Vec<Arc<dyn Tool>>,
        context: Arc<ExecutorContext>,
        additional_headers: Option<HashMap<String, String>>,
        label: Option<String>,
    ) -> Self {
        let name = &llm_def.name;
        // Log the number of tools being passed
        tracing::debug!("Initializing LLM {name} with {} server tools", tools.len());

        let model_logger = ModelLogger::new(None);
        let format = llm_def.tool_format.clone();

        Self {
            llm_def,
            tools,
            model_logger,
            context,
            additional_headers,
            label,
            format,
        }
    }

    pub fn get_llm_def(&self) -> &LlmDefinition {
        &self.llm_def
    }

    /// Helper function to extract just the content string from the first choice in a response
    pub fn extract_first_choice(response: &CreateChatCompletionResponse) -> String {
        let choice = &response.choices[0];
        choice.message.content.clone().unwrap_or_default()
    }

    /// Parse tool calls from content based on format
    pub fn parse_tool_calls_by_format(
        content: &str,
        parser: &Box<dyn ToolCallParser>,
    ) -> Result<Vec<ToolCall>, AgentError> {
        tracing::info!(
            "######## Parsing content: ######\n\n {:?} \n\n####################",
            content
        );

        // Helper to clip content for error messages
        let clip_content = |content: &str| -> String {
            if content.len() > 200 {
                format!(
                    "{}...[truncated {} chars]",
                    &content[..200],
                    content.len() - 200
                )
            } else {
                content.to_string()
            }
        };

        let result = match parser.parse(content) {
            Ok(result) => result,
            Err(e) => {
                tracing::error!("Error parsing tool calls: {}", e);
                return Err(AgentError::Parsing(format!(
                    "Error parsing tool calls: {}",
                    e
                )));
            }
        };
        if result.is_empty() {
            return Err(AgentError::Parsing(format!(
                "No tool calls found in content: {}",
                clip_content(content)
            )));
        }
        Ok(result)
    }

    pub async fn get_parser(&self) -> Option<Box<dyn ToolCallParser>> {
        let tools = self.context.get_tools().await;

        distri_parsers::ParserFactory::create_parser(
            &self.format,
            tools.iter().map(|t| t.get_tool_definition().name).collect(),
        )
    }

    /// Execute with optional format override
    pub async fn execute(&self, messages: &[Message]) -> Result<LLMResponse, AgentError> {
        let ms = self
            .llm_def
            .ms()
            .map_err(AgentError::InvalidConfiguration)?;
        let ctx_fields = llm_gateway::observability::ContextFields {
            thread_id: &self.context.thread_id,
            task_id: &self.context.task_id,
            run_id: &self.context.run_id,
            agent_id: &self.context.agent_id,
            user_id: &self.context.user_id,
            workspace_id: self.context.workspace_id.as_deref(),
            channel_id: self.context.channel_id.as_deref(),
        };
        let inf_attrs =
            llm_gateway::observability::GenAiInferenceSpan::from_model_settings(&ms, &ctx_fields);
        let span = llm_gateway::observability::builder::inference_span(&inf_attrs);
        let start = std::time::Instant::now();

        tracing::debug!("Executing LLM call with {} messages", messages.len());

        let sanitized_messages = self.sanitize_messages(messages);

        llm_gateway::observability::recorder::record_inference_input(&span, &sanitized_messages);
        let tool_defs: Vec<_> = self.tools.iter().map(|t| t.get_tool_definition()).collect();
        llm_gateway::observability::recorder::record_inference_tools(&span, &tool_defs);
        tracing::info!(
            target: "llm.execute",
            "LLM request (non-stream) model={}, provider={:?}, max_tokens={:?}, temperature={:?}, tool_format={:?}, tools={} messages={}",
            if ms.model.is_empty() { "unset" } else { &ms.model },
            ms.inner.provider,
            ms.inner.max_tokens,
            ms.inner.temperature,
            self.llm_def.tool_format,
            self.tools.len(),
            sanitized_messages.len()
        );
        tracing::debug!(target: "llm.execute", "LLM model_settings = {:?}", self.llm_def.model_settings);
        tracing::trace!(target: "llm.execute.messages", "Messages = {:?}", sanitized_messages);

        // Validate context size using the context manager
        tracing::debug!("📏 Validating context size for completion...");
        let context_manager = crate::agent::context_size_manager::ContextSizeManager::default();
        context_manager.validate_context_size(&sanitized_messages, ms.effective_context_size())?;
        tracing::debug!("✅ Context size validation passed for completion");

        let llm_messages = self.map_messages(&sanitized_messages)?;
        let request = self.build_request(llm_messages)?;
        let message_count = request.messages.len();

        let settings = format!("Max Tokens: {:?}", ms.inner.max_tokens);

        self.model_logger.log_model_execution(
            &self.llm_def.name,
            &if ms.model.is_empty() {
                "unset"
            } else {
                &ms.model
            },
            message_count,
            Some(&settings),
            None,
        );

        let recorder = crate::llm_call::LlmCallRecorder::begin(
            self.context.clone(),
            &ms.model,
            ms.inner.provider.provider_id(),
            false,
            self.label.as_deref().unwrap_or("agent"),
            &sanitized_messages,
            tool_defs.clone(),
        )
        .await?;

        tracing::debug!("Sending chat completion request");
        let response = match completion(
            &self.llm_def,
            request,
            self.context.clone(),
            self.additional_headers.clone(),
            self.label.clone(),
        )
        .instrument(span.clone())
        .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("LLM request failed: {}", e);
                let elapsed = start.elapsed().as_millis() as u64;
                llm_gateway::observability::recorder::record_inference_response(
                    &span,
                    Some(ms.model.as_str()),
                    None,
                    &["error".to_string()],
                    None,
                    None,
                    None,
                    None,
                    elapsed,
                    None,
                );
                recorder.finish_err(&e, None).await;
                return Err(e);
            }
        };

        let usage = response.usage.as_ref().map(|u| distri_types::TokenUsage {
            input_tokens: u.prompt_tokens,
            output_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
        });

        // Track usage (exactly one ledger record per call) and model in context
        recorder
            .finish_ok(response.usage.as_ref().map(chat_provider_usage))
            .await;
        if !ms.model.is_empty() {
            self.context.set_usage_model(ms.model.clone()).await;
        }

        self.model_logger.log_model_execution(
            &self.llm_def.name,
            &if ms.model.is_empty() {
                "unset"
            } else {
                &ms.model
            },
            message_count,
            None,
            usage.as_ref().map(|u| u.total_tokens),
        );

        let choice = &response.choices[0];
        let finish_reason = choice
            .finish_reason
            .unwrap_or(async_openai::types::chat::FinishReason::Stop);
        let content = choice.message.content.clone().unwrap_or_default();
        let format = self.llm_def.tool_format.clone();
        let mut tool_calls = if format == ToolCallFormat::Provider {
            // Native tool calling enabled - extract from API response
            let native_tool_calls = choice
                .message
                .tool_calls
                .as_ref()
                .map(|tool_calls| {
                    tool_calls
                        .iter()
                        .cloned()
                        .map(|tool_call| LLMExecutor::map_tool_call(&tool_call))
                        .collect::<Result<Vec<_>, _>>()
                })
                .unwrap_or(Ok(vec![]))?;

            native_tool_calls
        } else {
            let parser = self.get_parser().await;
            if let Some(parser) = parser {
                Self::parse_tool_calls_by_format(&content, &parser)?
            } else {
                Vec::new()
            }
        };

        // Ensure tool_call_id is always populated
        Self::ensure_tool_call_ids(&mut tool_calls);

        // Emit text events for consistency with streaming
        let message_id = uuid::Uuid::new_v4().to_string();
        let step_id = self.context.get_current_step_id().await.unwrap_or_default();

        // Emit text message start
        self.context
            .emit(AgentEventType::TextMessageStart {
                message_id: message_id.clone(),
                role: crate::types::MessageRole::Assistant,
                step_id: step_id.clone(),
            })
            .await;

        // Emit text message content
        if !content.is_empty() {
            self.context
                .emit(AgentEventType::TextMessageContent {
                    message_id: message_id.clone(),
                    step_id: step_id.clone(),
                    delta: content.clone(),
                    stripped_content: None,
                })
                .await;
        }

        // Emit text message end
        self.context
            .emit(AgentEventType::TextMessageEnd {
                message_id: message_id.clone(),
                step_id: step_id.clone(),
            })
            .await;

        // Create and save assistant message immediately after parsing
        let mut assistant_msg = crate::types::Message::assistant(content.clone(), None);
        // Set agent_id to track which agent generated this message
        assistant_msg.agent_id = Some(self.context.agent_id.clone());
        for tool_call in &tool_calls {
            assistant_msg
                .parts
                .push(crate::types::Part::ToolCall(tool_call.clone()));
        }
        self.context.save_message(&assistant_msg).await;
        self.context
            .set_current_message_id(Some(assistant_msg.id.clone()))
            .await;

        let elapsed = start.elapsed().as_millis() as u64;
        let (inp, out) = usage
            .as_ref()
            .map(|u| (u.input_tokens, u.output_tokens))
            .unwrap_or((0, 0));
        let cost = crate::agent::pricing::estimate_cost(&ms.model, inp, out, 0);

        {
            use llm_gateway::observability::recorder::{
                nonzero_tokens, record_context_window, record_inference_output,
                record_inference_response,
            };
            record_inference_output(&span, &content, &tool_calls);
            record_context_window(&span, ms.effective_context_size(), inp);
            record_inference_response(
                &span,
                Some(ms.model.as_str()),
                None,
                &[format!("{:?}", finish_reason)],
                nonzero_tokens(inp),
                nonzero_tokens(out),
                None,
                None,
                elapsed,
                cost,
            );
        }

        Ok(LLMResponse {
            finish_reason,
            tool_calls,
            content,
            usage,
        })
    }

    /// Execute streaming with optional format override
    pub async fn execute_stream(
        &self,
        messages: &[Message],
        context: Arc<ExecutorContext>,
    ) -> Result<StreamResult, AgentError> {
        let ms = self
            .llm_def
            .ms()
            .map_err(AgentError::InvalidConfiguration)?;
        let ctx_fields = llm_gateway::observability::ContextFields {
            thread_id: &self.context.thread_id,
            task_id: &self.context.task_id,
            run_id: &self.context.run_id,
            agent_id: &self.context.agent_id,
            user_id: &self.context.user_id,
            workspace_id: self.context.workspace_id.as_deref(),
            channel_id: self.context.channel_id.as_deref(),
        };
        let inf_attrs =
            llm_gateway::observability::GenAiInferenceSpan::from_model_settings(&ms, &ctx_fields);
        let span = llm_gateway::observability::builder::inference_span(&inf_attrs);
        // The span is entered only while the stream opens; the chunks are read
        // outside it. Stamp its end when this call returns, not at that first exit.
        let _span_end = llm_gateway::observability::recorder::SpanEndGuard::new(span.clone());
        let start = std::time::Instant::now();

        tracing::debug!(
            "Executing streaming LLM call with {} messages",
            messages.len()
        );

        let sanitized_messages = self.sanitize_messages(messages);

        llm_gateway::observability::recorder::record_inference_input(&span, &sanitized_messages);
        let tool_defs: Vec<_> = self.tools.iter().map(|t| t.get_tool_definition()).collect();
        llm_gateway::observability::recorder::record_inference_tools(&span, &tool_defs);
        tracing::info!(
            target: "llm.execute_stream",
            "LLM request (stream) model={}, provider={:?}, max_tokens={:?}, temperature={:?}, tool_format={:?}, tools={} messages={}",
            if ms.model.is_empty() { "unset" } else { &ms.model },
            ms.inner.provider,
            ms.inner.max_tokens,
            ms.inner.temperature,
            self.llm_def.tool_format,
            self.tools.len(),
            sanitized_messages.len()
        );
        tracing::debug!(target: "llm.execute_stream", "LLM model_settings = {:?}", self.llm_def.model_settings);
        tracing::trace!(target: "llm.execute_stream.messages", "Messages = {:?}", sanitized_messages);

        // Validate context size using the context manager
        tracing::debug!("📏 Validating context size for streaming...");
        let context_manager = crate::agent::context_size_manager::ContextSizeManager::default();
        context_manager.validate_context_size(&sanitized_messages, ms.effective_context_size())?;
        tracing::debug!("✅ Context size validation passed for streaming");

        let step_id = context.get_current_step_id().await.unwrap_or_default();
        let llm_messages = self.map_messages(&sanitized_messages)?;
        let mut request = self.build_request(llm_messages)?;

        request.stream = Some(true);
        request.stream_options = Some(async_openai::types::chat::ChatCompletionStreamOptions {
            include_usage: Some(true),
            include_obfuscation: None,
        });
        let message_count = request.messages.len();

        let settings = format!("Max Tokens: {:?}", ms.inner.max_tokens);

        self.model_logger.log_model_execution(
            &self.llm_def.name,
            &if ms.model.is_empty() {
                "unset"
            } else {
                &ms.model
            },
            message_count,
            Some(&settings),
            None,
        );

        let recorder = crate::llm_call::LlmCallRecorder::begin(
            self.context.clone(),
            &ms.model,
            ms.inner.provider.provider_id(),
            true,
            self.label.as_deref().unwrap_or("agent"),
            &sanitized_messages,
            tool_defs.clone(),
        )
        .await?;

        tracing::debug!("Sending streaming chat completion request");

        let stream = completion_stream(
            &self.llm_def,
            request,
            self.context.clone(),
            self.additional_headers.clone(),
            self.label.clone(),
        )
        .instrument(span.clone())
        .await;

        // If stream creation fails, emit error event and return
        if let Err(e) = stream {
            let error_msg = format!("LLM stream request failed: {}", e);
            tracing::error!("{}", error_msg);

            // Emit RunError event so UI can display the error
            context
                .emit(AgentEventType::RunError {
                    message: error_msg.clone(),
                    code: Some("llm_stream_error".to_string()),
                    usage: None,
                })
                .await;

            recorder.finish_err(&e, None).await;
            return Err(AgentError::LLMError(e.to_string()));
        }
        let stream = stream.unwrap();

        let message_id = uuid::Uuid::new_v4().to_string();
        let mut current_content = String::new();
        let mut aggregated_tool_calls: Vec<ToolCall> = Vec::new();
        #[derive(Default, Clone)]
        struct PartialToolCall {
            id: Option<String>,
            name: Option<String>,
            arguments: String,
        }
        let partial_tool_calls: RwLock<HashMap<usize, PartialToolCall>> =
            RwLock::new(HashMap::new());

        tokio::pin!(stream);
        let mut text_started = false;
        let mut parser = self.get_parser().await;
        let mut stream_input_tokens: u32 = 0;
        let mut stream_output_tokens: u32 = 0;
        let mut stream_usage: Option<crate::llm_call::ProviderUsage> = None;

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => {
                    if let Some(usage) = chunk.usage {
                        let u = chat_provider_usage(&usage);
                        let acc = stream_usage.get_or_insert_with(Default::default);
                        acc.input_tokens += u.input_tokens;
                        acc.output_tokens += u.output_tokens;
                        acc.cached_tokens += u.cached_tokens;
                        acc.reasoning_tokens += u.reasoning_tokens;
                        stream_input_tokens += usage.prompt_tokens;
                        stream_output_tokens += usage.completion_tokens;
                    }
                    if let Some(choice) = chunk.choices.first() {
                        let delta = &choice.delta;

                        if let Some(content) = &delta.content {
                            if !text_started {
                                text_started = true;

                                context
                                    .emit(AgentEventType::TextMessageStart {
                                        message_id: message_id.clone(),
                                        role: Role::Assistant.into(),
                                        step_id: message_id.clone(),
                                    })
                                    .await;
                            }

                            // Process with streaming parser
                            let (delta_to_emit, verbose_blocks) = match parser
                                .as_mut()
                                .map(|p| p.process_chunk(content))
                                .unwrap_or(Ok(StreamParseResult {
                                    new_tool_calls: Vec::new(),
                                    stripped_content_blocks: None,
                                    has_partial_tool_call: false,
                                })) {
                                Ok(parse_result) => {
                                    // Add any new tool calls discovered
                                    if !parse_result.new_tool_calls.is_empty() {
                                        aggregated_tool_calls
                                            .extend(parse_result.new_tool_calls.clone());
                                    }

                                    // Return clean content and stripped blocks
                                    let clean_content = if let Some(ref blocks) =
                                        parse_result.stripped_content_blocks
                                    {
                                        // Extract non-tool-call content
                                        let clean: String = blocks
                                            .iter()
                                            .filter_map(|(_, content)| {
                                                if content.trim_start().starts_with('<')
                                                    && content.contains('>')
                                                {
                                                    None // Skip tool call blocks
                                                } else {
                                                    Some(content.as_str())
                                                }
                                            })
                                            .collect();

                                        if !clean.trim().is_empty() {
                                            clean
                                        } else if parse_result.has_partial_tool_call {
                                            String::new() // Hide content during partial tool calls
                                        } else {
                                            content.to_string()
                                        }
                                    } else if parse_result.has_partial_tool_call {
                                        String::new() // Hide content during partial tool calls
                                    } else {
                                        content.to_string()
                                    };
                                    let verbose_blocks = if context.verbose {
                                        parse_result.stripped_content_blocks
                                    } else {
                                        None
                                    };

                                    (clean_content, verbose_blocks)
                                }
                                Err(e) => {
                                    tracing::warn!("Streaming parser error: {}", e);
                                    (content.to_string(), None)
                                }
                            };
                            if !delta_to_emit.is_empty() {
                                current_content.push_str(&delta_to_emit);
                            }
                            // Send TextMessageContent event only if there's content to emit
                            if !delta_to_emit.is_empty() || verbose_blocks.is_some() {
                                context
                                    .emit(AgentEventType::TextMessageContent {
                                        message_id: message_id.clone(),
                                        step_id: step_id.clone(),
                                        delta: delta_to_emit,
                                        stripped_content: verbose_blocks,
                                    })
                                    .await;
                            }
                        }

                        // Handle tool calls if present
                        if let Some(tool_calls) = &delta.tool_calls {
                            tracing::debug!("Tool call stream chunk: {:#?}", tool_calls);
                            for tool_call in tool_calls {
                                let mut partials = partial_tool_calls.write().await;
                                let entry = partials
                                    .entry(tool_call.index as usize)
                                    .or_insert_with(PartialToolCall::default);

                                // Only set the id from a chunk that actually
                                // carries one. Some providers (notably
                                // Alibaba's qwen) send `Some("")` on the
                                // arguments-delta chunks which would
                                // overwrite the real id captured from the
                                // first chunk and force the
                                // `ensure_tool_call_ids` fallback to
                                // synthesize a UUID — breaking the
                                // tool_call_id ↔ tool_result correlation
                                // the LLM expects on the next turn.
                                if let Some(id) = tool_call.id.as_ref() {
                                    if !id.is_empty() {
                                        entry.id = Some(id.clone());
                                    }
                                }

                                if let Some(function) = &tool_call.function {
                                    if let Some(name) = function.name.clone() {
                                        if entry.name.is_none() {
                                            entry.name = Some(name);
                                        }
                                    }

                                    if let Some(arguments) = function.arguments.clone() {
                                        entry.arguments.push_str(&arguments);
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("OpenAI error: {}", e);

                    recorder.finish_err(&e, stream_usage).await;
                    return Err(AgentError::LLMError(e.to_string()));
                }
            }
        }

        let mut tool_calls = aggregated_tool_calls.clone();
        {
            let partials = partial_tool_calls.read().await;
            for partial in partials.values() {
                if partial.name.is_none() && partial.arguments.is_empty() {
                    continue;
                }

                let tool_call_id = partial
                    .id
                    .clone()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let tool_name = partial.name.clone().unwrap_or_default();

                let input = serde_json::from_str::<serde_json::Value>(&partial.arguments)
                    .unwrap_or_else(|_| serde_json::Value::String(partial.arguments.clone()));

                tool_calls.push(ToolCall {
                    tool_call_id,
                    tool_name,
                    input,
                });
            }
        }

        tool_calls.extend(
            parser
                .as_mut()
                .map(|p| p.finalize())
                .transpose()?
                .unwrap_or(Vec::new()),
        );

        // Verbose: per-call LLM summary
        if context.verbose && (stream_input_tokens > 0 || stream_output_tokens > 0) {
            let model = if ms.model.is_empty() {
                "unset"
            } else {
                &ms.model
            };
            context
                .emit_verbose(format!(
                    "[LLM] {}: {} in, {} out",
                    model,
                    format_k(stream_input_tokens as usize),
                    format_k(stream_output_tokens as usize),
                ))
                .await;
        }

        if text_started {
            context
                .emit(AgentEventType::TextMessageEnd {
                    message_id: message_id.clone(),
                    step_id: step_id.clone(),
                })
                .await;
        }

        let content = current_content.clone();

        {
            use llm_gateway::observability::recorder::record_inference_output;
            record_inference_output(&span, &content, &tool_calls);
        }

        // Create and save assistant message for fallback case
        let mut assistant_msg = crate::types::Message::assistant(content.clone(), None);
        // Set agent_id to track which agent generated this message
        assistant_msg.agent_id = Some(self.context.agent_id.clone());
        for tool_call in &tool_calls {
            assistant_msg
                .parts
                .push(crate::types::Part::ToolCall(tool_call.clone()));
        }
        self.context.save_message(&assistant_msg).await;
        self.context
            .set_current_message_id(Some(assistant_msg.id.clone()))
            .await;

        let elapsed = start.elapsed().as_millis() as u64;
        if !tool_calls.is_empty() {
            Self::ensure_tool_call_ids(&mut tool_calls);
        }
        let finish_reason = if !tool_calls.is_empty() {
            async_openai::types::chat::FinishReason::ToolCalls
        } else {
            async_openai::types::chat::FinishReason::Stop
        };
        let cost = crate::agent::pricing::estimate_cost(
            &ms.model,
            stream_input_tokens,
            stream_output_tokens,
            0,
        );
        {
            use llm_gateway::observability::recorder::{
                nonzero_tokens, record_context_window, record_inference_response,
            };
            record_context_window(&span, ms.effective_context_size(), stream_input_tokens);
            record_inference_response(
                &span,
                Some(ms.model.as_str()),
                None,
                &[format!("{:?}", finish_reason)],
                nonzero_tokens(stream_input_tokens),
                nonzero_tokens(stream_output_tokens),
                None,
                None,
                elapsed,
                cost,
            );
        }
        recorder.finish_ok(stream_usage).await;
        Ok(StreamResult {
            finish_reason,
            tool_calls,
            content,
        })
    }
    pub fn map_tools(&self) -> Vec<async_openai::types::chat::ChatCompletionTools> {
        self.tools
            .iter()
            .map(|t| {
                let mut definition = t.get_tool_definition();
                definition.parameters = Self::normalize_tool_parameters(definition.parameters);
                definition.into()
            })
            .collect()
    }

    fn normalize_tool_parameters(parameters: Value) -> Value {
        if parameters.is_null() || Self::is_object_schema(&parameters) {
            return parameters;
        }

        let mut properties = Map::new();
        properties.insert("input".to_string(), parameters);

        let mut schema = Map::new();
        schema.insert("type".to_string(), Value::String("object".to_string()));
        schema.insert("properties".to_string(), Value::Object(properties));
        schema.insert(
            "required".to_string(),
            Value::Array(vec![Value::String("input".to_string())]),
        );

        Value::Object(schema)
    }

    fn is_object_schema(value: &Value) -> bool {
        match value {
            Value::Object(map) => {
                if map
                    .get("type")
                    .and_then(|t| t.as_str())
                    .map(|t| t.eq_ignore_ascii_case("object"))
                    .unwrap_or(false)
                {
                    return true;
                }

                map.contains_key("properties")
            }
            _ => false,
        }
    }

    fn sanitize_messages(&self, messages: &[Message]) -> Vec<Message> {
        if self.llm_def.tool_format != ToolCallFormat::Provider {
            return messages.to_vec();
        }

        let mut available_responses = HashSet::new();
        for message in messages {
            for response in message.tool_responses() {
                available_responses.insert(response.tool_call_id.clone());
            }
        }

        let mut allowed_tool_ids = HashSet::new();
        let mut sanitized = Vec::with_capacity(messages.len());

        for message in messages {
            match message.role {
                MessageRole::Assistant => {
                    let tool_calls = message.tool_calls();
                    if tool_calls.is_empty() {
                        sanitized.push(message.clone());
                        continue;
                    }

                    let all_responses_exist = tool_calls
                        .iter()
                        .all(|tc| available_responses.contains(&tc.tool_call_id));

                    if all_responses_exist {
                        for tc in &tool_calls {
                            allowed_tool_ids.insert(tc.tool_call_id.clone());
                        }
                        sanitized.push(message.clone());
                    } else {
                        let mut stripped = message.clone();
                        stripped
                            .parts
                            .retain(|part| !matches!(part, Part::ToolCall(_)));
                        if !stripped.parts.is_empty() {
                            sanitized.push(stripped);
                        }
                    }
                }
                MessageRole::Tool => {
                    let responses = message.tool_responses();
                    if responses.is_empty() {
                        continue;
                    }

                    let filtered: Vec<_> = responses
                        .into_iter()
                        .filter(|resp| allowed_tool_ids.contains(&resp.tool_call_id))
                        .collect();

                    if filtered.is_empty() {
                        continue;
                    }

                    let mut preserved = message.clone();
                    preserved.parts = filtered.into_iter().map(Part::ToolResult).collect();
                    sanitized.push(preserved);
                }
                _ => sanitized.push(message.clone()),
            }
        }

        sanitized
    }

    pub fn build_request(
        &self,
        messages: Vec<ChatCompletionRequestMessage>,
    ) -> Result<CreateChatCompletionRequest, AgentError> {
        let settings = self
            .llm_def
            .ms()
            .map_err(AgentError::InvalidConfiguration)?;
        let model = if settings.model.is_empty() {
            "unset"
        } else {
            &settings.model
        };
        tracing::debug!("Building chat completion request with model: {}", model);

        let tools: Vec<async_openai::types::chat::ChatCompletionTools> = self.map_tools();

        let raw_name = format!("{}_schema", self.llm_def.name);
        let _name: String = raw_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();

        let tools = if !tools.is_empty() && self.llm_def.tool_format == ToolCallFormat::Provider {
            Some(tools)
        } else {
            None
        };

        // Force tool use when tools are provided.
        //
        // Exception: Qwen "thinking mode" models (qwen3.6-plus / qwq / qwen3)
        // reject `tool_choice: required` — DashScope returns HTTP 400
        // `InternalError.Algo.InvalidParameter: The tool_choice parameter does
        // not support being set to required or object in thinking mode`.
        // Fall back to Auto for those; the planner's tool-calling loop still
        // works, it just can't *force* a tool call.
        let is_qwen_thinking = {
            let m = model.to_ascii_lowercase();
            m.contains("qwen3") || m.contains("qwq")
        };
        let tool_choice = if tools.is_some() {
            if is_qwen_thinking {
                Some(
                    async_openai::types::chat::ChatCompletionToolChoiceOption::Mode(
                        async_openai::types::chat::ToolChoiceOptions::Auto,
                    ),
                )
            } else {
                Some(
                    async_openai::types::chat::ChatCompletionToolChoiceOption::Mode(
                        async_openai::types::chat::ToolChoiceOptions::Required,
                    ),
                )
            }
        } else {
            None
        };

        // Models that use max_completion_tokens instead of max_tokens.
        // These are newer OpenAI models (o-series, gpt-4.1+) that reject the legacy parameter.
        let uses_max_completion_tokens = model.contains("o1")
            || model.contains("o3")
            || model.contains("o4")
            || model.contains("gpt-4.1")
            || model.contains("gpt-5")
            || model.contains("gpt-6");

        let (legacy_max_tokens, new_max_completion_tokens) = if uses_max_completion_tokens {
            (None, settings.inner.max_tokens)
        } else {
            (settings.inner.max_tokens, None)
        };

        let request = CreateChatCompletionRequest {
            model: model.to_string(),
            messages,
            tools,
            temperature: settings.inner.temperature,
            top_p: settings.inner.top_p,
            #[allow(deprecated)]
            max_tokens: legacy_max_tokens,
            max_completion_tokens: new_max_completion_tokens,
            frequency_penalty: settings.inner.frequency_penalty,
            presence_penalty: settings.inner.presence_penalty,
            response_format: settings.inner.response_format.clone().map(|r| {
                // Unwrap user-provided response_format: expect { type: "json_schema", json_schema: { name, schema, strict } }
                // Use the inner schema; sanitize name to match OpenAI requirements.
                let (schema_value, provided_name) = if let Some(json_schema) = r.get("json_schema")
                {
                    (
                        json_schema
                            .get("schema")
                            .cloned()
                            .unwrap_or(json_schema.clone()),
                        json_schema
                            .get("name")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                    )
                } else {
                    (r.clone(), None)
                };

                let final_name_raw = provided_name.unwrap_or_else(|| raw_name.clone());
                let final_name: String = final_name_raw
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();

                async_openai::types::chat::ResponseFormat::JsonSchema {
                    json_schema: ResponseFormatJsonSchema {
                        description: None,
                        name: final_name,
                        schema: Some(schema_value),
                        strict: Some(true),
                    },
                }
            }),
            tool_choice,
            ..Default::default()
        };

        tracing::info!(
            target: "llm.build_request",
            "tool_choice={:?}, tools_present={}",
            request.tool_choice, request.tools.is_some()
        );
        self.model_logger.log_openai_messages(&request);
        Ok(request)
    }

    pub fn map_tool_call(
        tool_call: &ChatCompletionMessageToolCalls,
    ) -> Result<ToolCall, AgentError> {
        let (tool_call_id, tool_name, input) = match tool_call {
            ChatCompletionMessageToolCalls::Function(tool_call) => (
                tool_call.id.clone(),
                tool_call.function.name.clone(),
                tool_call.function.arguments.clone(),
            ),
            ChatCompletionMessageToolCalls::Custom(tool_call) => (
                tool_call.id.clone(),
                tool_call.custom_tool.name.clone(),
                tool_call.custom_tool.input.clone(),
            ),
        };

        let parsed_args =
            serde_json::from_str(&input).unwrap_or_else(|_| serde_json::Value::String(input));

        tracing::debug!(
            target: "llm.tool_call",
            "Received tool_call_id from provider: {:?} for tool {}",
            tool_call_id,
            tool_name
        );
        if tool_call_id.is_empty() {
            return Err(AgentError::LLMError(
                "Provider returned empty tool_call_id".to_string(),
            ));
        }
        Ok(ToolCall {
            tool_call_id,
            tool_name,
            input: parsed_args,
        })
    }

    fn ensure_tool_call_ids(tool_calls: &mut [ToolCall]) {
        for tc in tool_calls.iter_mut() {
            if tc.tool_call_id.is_empty() {
                tracing::warn!(target: "llm.tool_call", "tool_call_id empty; generating fallback uuid");
                tc.tool_call_id = uuid::Uuid::new_v4().to_string();
            }
        }
    }

    pub fn map_part(&self, p: &Part) -> Option<ChatCompletionRequestUserMessageContentPart> {
        match p {
            Part::Text(text) => Some(ChatCompletionRequestUserMessageContentPart::Text(
                ChatCompletionRequestMessageContentPartText {
                    text: text.to_string(),
                },
            )),
            Part::Image(image) => image.as_image_url().map(|url| {
                ChatCompletionRequestUserMessageContentPart::ImageUrl(
                    ChatCompletionRequestMessageContentPartImage {
                        image_url: ImageUrl {
                            url: url,
                            detail: None,
                        },
                    },
                )
            }),
            Part::File(file) => build_openai_file_part(file),
            _ => None,
        }
    }
    pub fn map_messages(
        &self,
        messages: &[Message],
    ) -> Result<Vec<ChatCompletionRequestMessage>, AgentError> {
        let provider = &self
            .llm_def
            .ms()
            .map_err(AgentError::InvalidConfiguration)?
            .inner
            .provider;
        let messages = messages
            .iter()
            .map(|m| {
                let msgs = match m.role {
                    MessageRole::User => {
                        let mut msg = ChatCompletionRequestUserMessageArgs::default();

                        if m.parts.len() == 1 {
                            let text = m.as_text().unwrap_or_default();
                            msg.content(text);
                        } else {
                            let parts: Vec<ChatCompletionRequestUserMessageContentPart> = m
                                .parts
                                .iter()
                                .filter(|p| matches!(p, Part::Text(_) | Part::Image(_) | Part::File(_)))
                                .map(|p| self.map_part(p))
                                .filter(|p| p.is_some())
                                .map(|p| p.unwrap())
                                .collect();
                            msg.content(parts);
                        }
                        if let Some(name) = &m.name {
                            msg.name(name);
                        }
                        vec![ChatCompletionRequestMessage::User(msg.build().unwrap())]
                    }
                    MessageRole::Assistant => {
                        let mut msg = ChatCompletionRequestAssistantMessageArgs::default();

                        if let Some(content) = m.as_text() {
                            msg.content(content);
                        }

                        if let Some(name) = &m.name {
                            msg.name(name);
                        }
                        let tool_calls = m.tool_calls();
                        // Only send tool calls if tools are supported
                        if !tool_calls.is_empty()
                            && self.llm_def.tool_format == ToolCallFormat::Provider
                        {
                            let tool_calls: Vec<ChatCompletionMessageToolCalls> = tool_calls
                                .iter()
                                .map(|tc| {
                                    ChatCompletionMessageToolCalls::Function(
                                        ChatCompletionMessageToolCall {
                                            id: tc.tool_call_id.clone(),
                                            function: async_openai::types::chat::FunctionCall {
                                                name: tc.tool_name.clone(),
                                                arguments: serde_json::to_string(&tc.input.clone())
                                                    .unwrap_or_default(),
                                            },
                                        },
                                    )
                                })
                                .collect();
                            msg.tool_calls(tool_calls);
                        }

                        vec![ChatCompletionRequestMessage::Assistant(
                            msg.build().unwrap(),
                        )]
                    }
                    MessageRole::System => {
                        let mut msg = ChatCompletionRequestSystemMessageArgs::default();
                        msg.content(m.as_text().unwrap_or_default());
                        if let Some(name) = &m.name {
                            msg.name(name);
                        }
                        vec![ChatCompletionRequestMessage::System(msg.build().unwrap())]
                    }
                    MessageRole::Tool => {
                        let tool_responses = m.tool_responses();

                        if self.llm_def.tool_format == ToolCallFormat::Provider {
                            let mut msgs = vec![];
                            let mut image_parts: Vec<ChatCompletionRequestUserMessageContentPart> = vec![];

                            for response in tool_responses {
                                // Collect text/data parts for tool message, images for user message
                                let mut text_content = String::new();

                                for part in &response.parts {
                                    match part {
                                        Part::Text(text) => {
                                            if !text_content.is_empty() {
                                                text_content.push('\n');
                                            }
                                            text_content.push_str(text);
                                        }
                                        Part::Image(file_type) => {
                                            // Collect images to send in a follow-up user message
                                            if let Some(url) = file_type.as_image_url() {
                                                image_parts.push(
                                                    ChatCompletionRequestUserMessageContentPart::ImageUrl(
                                                        ChatCompletionRequestMessageContentPartImage {
                                                            image_url: ImageUrl {
                                                                url,
                                                                detail: None,
                                                            },
                                                        },
                                                    ),
                                                );
                                            }
                                        }
                                        Part::Data(data) => {
                                            if !text_content.is_empty() {
                                                text_content.push('\n');
                                            }
                                            text_content.push_str(&serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string()));
                                        }
                                        Part::Artifact(artifact) => {
                                            if !text_content.is_empty() {
                                                text_content.push('\n');
                                            }
                                            if let Some(preview) = &artifact.preview {
                                                text_content.push_str(&format!("[Artifact: {}]\n{}", artifact.file_id, preview));
                                            } else {
                                                text_content.push_str(&format!("[Artifact: {}] {}", artifact.file_id, artifact.summary()));
                                            }
                                        }
                                        Part::File(file) => {
                                            if !text_content.is_empty() {
                                                text_content.push('\n');
                                            }
                                            text_content.push_str(&file_breadcrumb(file));
                                            if let Some(part) = build_openai_file_part(file) {
                                                image_parts.push(part);
                                            }
                                        }
                                        _ => {}
                                    }
                                }

                                // If no text content, provide a default
                                if text_content.is_empty() {
                                    text_content = "Tool executed successfully".to_string();
                                }

                                let msg = ChatCompletionRequestToolMessage {
                                    content: ChatCompletionRequestToolMessageContent::Text(text_content),
                                    tool_call_id: response.tool_call_id.clone(),
                                };
                                msgs.push(ChatCompletionRequestMessage::Tool(msg));
                            }

                            // If there are images, add them in a user message after tool results
                            if !image_parts.is_empty() {
                                // Add context text before images
                                image_parts.insert(0, ChatCompletionRequestUserMessageContentPart::Text(
                                    ChatCompletionRequestMessageContentPartText {
                                        text: "[Tool result images:]".to_string(),
                                    },
                                ));
                                let mut user_msg = ChatCompletionRequestUserMessageArgs::default();
                                user_msg.content(image_parts);
                                msgs.push(ChatCompletionRequestMessage::User(user_msg.build().unwrap()));
                            }

                            return msgs;
                            // If tools are not supported, we need to send the tool responses as a user message
                        } else {
                            let mut msg = ChatCompletionRequestUserMessageArgs::default();
                            let mut content_parts: Vec<ChatCompletionRequestUserMessageContentPart> = vec![];

                            for response in &tool_responses {
                                // Add text header for each tool response
                                content_parts.push(ChatCompletionRequestUserMessageContentPart::Text(
                                    ChatCompletionRequestMessageContentPartText {
                                        text: format!("[Tool result for {}]:", response.tool_name),
                                    },
                                ));

                                for part in &response.parts {
                                    match part {
                                        Part::Text(text) => {
                                            content_parts.push(ChatCompletionRequestUserMessageContentPart::Text(
                                                ChatCompletionRequestMessageContentPartText {
                                                    text: text.clone(),
                                                },
                                            ));
                                        }
                                        Part::Image(file_type) => {
                                            if let Some(url) = file_type.as_image_url() {
                                                content_parts.push(
                                                    ChatCompletionRequestUserMessageContentPart::ImageUrl(
                                                        ChatCompletionRequestMessageContentPartImage {
                                                            image_url: ImageUrl {
                                                                url,
                                                                detail: None,
                                                            },
                                                        },
                                                    ),
                                                );
                                            }
                                        }
                                        Part::Data(data) => {
                                            content_parts.push(ChatCompletionRequestUserMessageContentPart::Text(
                                                ChatCompletionRequestMessageContentPartText {
                                                    text: serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string()),
                                                },
                                            ));
                                        }
                                        Part::Artifact(artifact) => {
                                            let text = if let Some(preview) = &artifact.preview {
                                                format!("[Artifact: {}]\n{}", artifact.file_id, preview)
                                            } else {
                                                format!("[Artifact: {}] {}", artifact.file_id, artifact.summary())
                                            };
                                            content_parts.push(ChatCompletionRequestUserMessageContentPart::Text(
                                                ChatCompletionRequestMessageContentPartText { text },
                                            ));
                                        }
                                        Part::File(file) => {
                                            if let Some(part) = build_openai_file_part(file) {
                                                content_parts.push(part);
                                            } else {
                                                content_parts.push(ChatCompletionRequestUserMessageContentPart::Text(
                                                    ChatCompletionRequestMessageContentPartText {
                                                        text: file_breadcrumb(file),
                                                    },
                                                ));
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }

                            msg.content(content_parts);
                            vec![ChatCompletionRequestMessage::User(msg.build().unwrap())]
                        }
                    }
                    MessageRole::Developer => {
                        // Developer messages are used for adding context without showing in UI.
                        // For OpenAI, use the developer role. For other providers, map to user.
                        match provider {
                            ModelProvider::OpenAI {} => {
                                let mut msg =
                                    ChatCompletionRequestDeveloperMessageArgs::default();
                                msg.content(m.as_text().unwrap_or_default());
                                if let Some(name) = &m.name {
                                    msg.name(name);
                                }
                                vec![ChatCompletionRequestMessage::Developer(msg.build().unwrap())]
                            }
                            _ => {
                                // For non-OpenAI providers, map developer to user
                                let mut msg = ChatCompletionRequestUserMessageArgs::default();
                                msg.content(m.as_text().unwrap_or_default());
                                if let Some(name) = &m.name {
                                    msg.name(name);
                                }
                                vec![ChatCompletionRequestMessage::User(msg.build().unwrap())]
                            }
                        }
                    }
                };
                msgs
            })
            .flatten()
            .collect::<Vec<_>>();
        Ok(messages)
    }
}

async fn completion(
    llm_def: &LlmDefinition,
    mut request: CreateChatCompletionRequest,
    context: Arc<ExecutorContext>,
    additional_headers: Option<HashMap<String, String>>,
    label: Option<String>,
) -> Result<CreateChatCompletionResponse, AgentError> {
    request.safety_identifier = Some(context.user_id.clone());
    let client = get_client_with_context(llm_def, context, additional_headers, label).await?;
    let model = request.model.clone();
    let response = client.chat().create(request).await.map_err(|e| {
        let ms = llm_def.ms().ok();
        let pcc = ms.map(|m| crate::provider_config::ProviderClientConfig::from(&m.inner.provider));
        tracing::error!(
            target: "llm.error",
            model = %model,
            llm_name = %llm_def.name,
            provider = %ms.as_ref().map(|m| provider_label(m)).unwrap_or_else(|| "unknown".into()),
            base_url = %pcc.as_ref().map(|c| c.base_url.clone()).unwrap_or_default(),
            "LLM request failed: {}",
            e
        );
        AgentError::LLMError(format!(
            "{} (model={}, provider={})",
            e,
            model,
            ms.map(|m| provider_error_label(m))
                .unwrap_or_else(|| "unknown".into()),
        ))
    })?;
    Ok(response)
}

async fn completion_stream(
    llm_def: &LlmDefinition,
    mut request: CreateChatCompletionRequest,
    context: Arc<ExecutorContext>,
    additional_headers: Option<HashMap<String, String>>,
    label: Option<String>,
) -> Result<
    impl Stream<Item = Result<CreateChatCompletionStreamResponse, async_openai::error::OpenAIError>>,
    AgentError,
> {
    request.safety_identifier = Some(context.user_id.clone());
    let client = get_client_with_context(llm_def, context, additional_headers, label).await?;
    let model = request.model.clone();
    let stream = client.chat().create_stream(request).await.map_err(|e| {
        let ms = llm_def.ms().ok();
        let pcc = ms.map(|m| crate::provider_config::ProviderClientConfig::from(&m.inner.provider));
        tracing::error!(
            target: "llm.error",
            model = %model,
            llm_name = %llm_def.name,
            provider = %ms.as_ref().map(|m| provider_label(m)).unwrap_or_else(|| "unknown".into()),
            base_url = %pcc.as_ref().map(|c| c.base_url.clone()).unwrap_or_default(),
            "LLM stream request failed: {}",
            e
        );
        AgentError::LLMError(format!(
            "{} (model={}, provider={})",
            e,
            model,
            ms.map(|m| provider_error_label(m))
                .unwrap_or_else(|| "unknown".into()),
        ))
    })?;
    // Azure OpenAI interleaves content-filter annotation chunks
    // (`{"choices":[{"content_filter_offsets":…,"content_filter_results":…}]}`) that carry no
    // `delta`. async-openai can't deserialize them and the error aborted the whole turn. They hold
    // no content, so drop them; the stream keeps going after a deserialize error.
    let stream = stream.filter(|item| {
        let skip = matches!(
            item,
            Err(async_openai::error::OpenAIError::JSONDeserialize(_, body))
                if is_content_filter_annotation(body)
        );
        if skip {
            tracing::debug!(target: "llm.stream", "skipping Azure content-filter annotation chunk");
        }
        futures::future::ready(!skip)
    });
    Ok(stream)
}

/// A streamed chunk whose choices carry only Azure content-filter metadata (no `delta`).
fn is_content_filter_annotation(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(choices) = v.get("choices").and_then(|c| c.as_array()) else {
        return false;
    };
    !choices.is_empty()
        && choices.iter().all(|c| {
            c.get("delta").is_none()
                && (c.get("content_filter_results").is_some()
                    || c.get("content_filter_offsets").is_some())
        })
}

/// Get the secret store from the executor context
fn get_secret_store(
    context: &Arc<ExecutorContext>,
) -> Option<Arc<dyn distri_types::stores::SecretStore>> {
    // First check if context has its own stores
    if let Some(ref stores) = context.stores {
        return stores.secret_store.clone();
    }
    // Fall back to orchestrator's stores
    context
        .orchestrator
        .as_ref()
        .and_then(|o| o.stores.secret_store.clone())
}

async fn get_client_with_context(
    llm_def: &LlmDefinition,
    context: Arc<ExecutorContext>,
    additional_headers: Option<HashMap<String, String>>,
    label: Option<String>,
) -> Result<Client<GatewayConfig>, AgentError> {
    let secret_store = get_secret_store(&context);
    let secret_resolver = crate::secrets::SecretResolver::new(secret_store);

    // Validate that required secrets are configured
    let ms = llm_def.ms().map_err(AgentError::InvalidConfiguration)?;
    let pcc = crate::provider_config::ProviderClientConfig::from(&ms.inner.provider);
    tracing::info!(
        target: "llm.call",
        llm_name = %llm_def.name,
        model = %ms.model,
        provider = %provider_label(&ms),
        base_url = %pcc.base_url,
        thread_id = %context.thread_id,
        task_id = %context.task_id,
        agent_id = %context.agent_id,
        "building LLM client (chat completions)"
    );
    if pcc.base_url.is_empty() {
        return Err(AgentError::InvalidConfiguration(format!(
            "base_url is empty for provider {} (model={})",
            provider_label(&ms),
            ms.model,
        )));
    }
    secret_resolver
        .validate_provider(&ms.inner.provider)
        .await?;

    if matches!(&ms.inner.provider, ModelProvider::Anthropic { .. }) {
        return Err(AgentError::InvalidConfiguration(
            "Anthropic provider should use ClaudeLLMExecutor, not the OpenAI client path"
                .to_string(),
        ));
    }

    let pcc = crate::provider_config::ProviderClientConfig::from(&ms.inner.provider);
    let mut headers = get_headers(llm_def, additional_headers, label);

    // Resolve API key: inline from config or from secret store
    let api_key = if let Some(key) = &pcc.inline_api_key {
        key.clone()
    } else if !pcc.api_key_secret.is_empty() {
        // The stored key goes only where its allowed hosts say (T7145).
        secret_resolver
            .resolve_provider_key(&ms.inner.provider)
            .await?
    } else {
        String::new()
    };

    // Send api-key header for Azure-style endpoints
    if pcc.send_api_key_header && !api_key.is_empty() {
        headers.insert("api-key".to_string(), api_key.clone());
    }

    // Merge extra headers from provider config
    for (k, v) in &pcc.extra_headers {
        headers.insert(k.clone(), v.clone());
    }

    let gw_context = llm_gateway::GatewayContext {
        thread_id: Some(context.thread_id.clone()),
        run_id: Some(context.run_id.clone()),
    };
    // The base URL may be the workspace's: the client goes only to public
    // addresses (T69). The URL itself is checked here, its host when it is
    // looked up, and every redirect.
    let http = crate::net_guard::Guard::current()
        .reqwest012_client(Some(&pcc.base_url), true, None)
        .map_err(|e| AgentError::InvalidConfiguration(e.to_string()))?;
    let mut config = GatewayConfig::default()
        .with_api_base(pcc.base_url)
        .with_api_key(api_key)
        .with_context(gw_context)
        .with_additional_headers(headers);

    if let Some(pid) = &pcc.project_id {
        config = config.with_project_id(pid);
    }

    for (k, v) in &pcc.query_params {
        config = config.with_query_param(k, v);
    }

    Ok(Client::with_config(config).with_http_client(http))
}

fn get_headers(
    llm_def: &LlmDefinition,
    additional_headers: Option<HashMap<String, String>>,
    label: Option<String>,
) -> HashMap<String, String> {
    let mut headers = additional_headers.clone().unwrap_or_default();

    if let Some(label) = label {
        headers.insert("X-Label".to_string(), label);
    } else {
        headers.insert("X-Label".to_string(), llm_def.name.clone());
    }
    headers
}

#[async_trait::async_trait]
impl LLMExecutorTrait for LLMExecutor {
    async fn execute(&self, messages: &[Message]) -> Result<LLMResponse, AgentError> {
        self.execute(messages).await
    }

    async fn execute_stream(
        &self,
        messages: &[Message],
        context: Arc<ExecutorContext>,
    ) -> Result<StreamResult, AgentError> {
        self.execute_stream(messages, context).await
    }
}

#[async_trait::async_trait]
impl LLMExecutorTrait for crate::claude_llm::ClaudeLLMExecutor {
    async fn execute(&self, messages: &[Message]) -> Result<LLMResponse, AgentError> {
        self.execute(messages).await
    }

    async fn execute_stream(
        &self,
        messages: &[Message],
        context: Arc<ExecutorContext>,
    ) -> Result<StreamResult, AgentError> {
        self.execute_stream(messages, context).await
    }
}

#[async_trait::async_trait]
impl LLMExecutorTrait for crate::openai_responses_llm::OpenAIResponsesLLMExecutor {
    async fn execute(&self, messages: &[Message]) -> Result<LLMResponse, AgentError> {
        self.execute(messages).await
    }

    async fn execute_stream(
        &self,
        messages: &[Message],
        context: Arc<ExecutorContext>,
    ) -> Result<StreamResult, AgentError> {
        self.execute_stream(messages, context).await
    }
}

/// Factory function to create the appropriate LLM executor based on provider and API format.
/// Returns a trait object so callers don't need to match on provider type.
///
/// Routing logic:
/// - Anthropic provider → ClaudeLLMExecutor
/// - OpenAI-family providers with Responses API format → OpenAIResponsesLLMExecutor
/// - Everything else → LLMExecutor (Chat Completions)
///
/// The API format is determined by `model_settings.api_format` (defaults to auto-detection
/// based on model name, e.g. "codex-*" → Responses API).
/// Builds LLM executors in place of the provider factory (see
/// `AgentOrchestratorBuilder::with_llm_executor_factory`). Returning `None`
/// falls back to the provider's executor.
pub trait LlmExecutorFactory: Send + Sync {
    fn create(
        &self,
        llm_def: &LlmDefinition,
        tools: &[Arc<dyn crate::tools::Tool>],
        context: Arc<ExecutorContext>,
    ) -> Option<Box<dyn LLMExecutorTrait>>;
}

pub fn create_llm_executor(
    llm_def: LlmDefinition,
    tools: Vec<Arc<dyn crate::tools::Tool>>,
    context: Arc<ExecutorContext>,
    additional_headers: Option<HashMap<String, String>>,
    label: Option<String>,
) -> Result<Box<dyn LLMExecutorTrait>, AgentError> {
    if let Some(factory) = context
        .orchestrator
        .as_ref()
        .and_then(|o| o.llm_executor_factory.clone())
    {
        if let Some(executor) = factory.create(&llm_def, &tools, context.clone()) {
            return Ok(executor);
        }
    }
    let ms = llm_def.ms().map_err(AgentError::InvalidConfiguration)?;
    let provider = &ms.inner.provider;

    match provider {
        // Anthropic and Z.ai (Anthropic-compatible coding plan) both speak the
        // Messages wire format → ClaudeLLMExecutor.
        ModelProvider::Anthropic { .. } | ModelProvider::ZAi { .. } => {
            Ok(Box::new(crate::claude_llm::ClaudeLLMExecutor::new(
                llm_def,
                tools,
                context,
                additional_headers,
                label,
            )))
        }
        // OpenAI-family providers: check api_format to decide Completions vs Responses
        ModelProvider::OpenAI {}
        | ModelProvider::OpenAICompatible { .. }
        | ModelProvider::AzureOpenAI { .. }
        | ModelProvider::Gemini { .. }
        | ModelProvider::AzureAiFoundry { .. }
        | ModelProvider::AwsBedrock { .. }
        | ModelProvider::GoogleVertex { .. }
        | ModelProvider::AlibabaCloud { .. } => {
            let resolved = ms.inner.api_format.resolve(&ms.model);
            if resolved == distri_types::ResolvedOpenAiApiFormat::Responses {
                Ok(Box::new(
                    crate::openai_responses_llm::OpenAIResponsesLLMExecutor::new(
                        llm_def,
                        tools,
                        context,
                        additional_headers,
                        label,
                    ),
                ))
            } else {
                Ok(Box::new(LLMExecutor::new(
                    llm_def,
                    tools,
                    context,
                    additional_headers,
                    label,
                )))
            }
        }
        // fal.ai is image-only; pinning it as an agent's LLM is a config
        // error. Image generation goes through `POST /v1/images/generations`,
        // not the agent loop.
        ModelProvider::FalAi { .. } => Err(AgentError::InvalidConfiguration(
            "fal.ai is an image-generation provider and cannot be used as an agent's LLM; \
             use `POST /v1/images/generations` instead"
                .to_string(),
        )),
    }
}

fn format_k(count: usize) -> String {
    if count >= 1000 {
        format!("{:.1}k", count as f64 / 1000.0)
    } else {
        format!("{}", count)
    }
}

#[cfg(test)]
mod chat_file_tests {
    use super::*;

    #[test]
    fn build_openai_file_part_emits_chat_file_for_bytes() {
        let part = build_openai_file_part(&FileType::Bytes {
            bytes: "JVBERi0xLjQK".to_string(),
            mime_type: "application/pdf".to_string(),
            name: Some("r.pdf".to_string()),
        });
        let part = part.expect("expected Some(File content part)");
        let v = serde_json::to_value(&part).unwrap();
        assert_eq!(v["type"], "file");
        assert_eq!(v["file"]["file_data"], "JVBERi0xLjQK");
        assert_eq!(v["file"]["filename"], "r.pdf");
    }

    #[test]
    fn build_openai_file_part_returns_none_for_url() {
        let part = build_openai_file_part(&FileType::Url {
            url: "https://example.com/d.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            name: None,
        });
        assert!(
            part.is_none(),
            "URL files cannot be sent inline through Chat-Completions content"
        );
    }

    #[test]
    fn file_breadcrumb_includes_name_and_mime() {
        let bc = file_breadcrumb(&FileType::Bytes {
            bytes: "x".to_string(),
            mime_type: "application/pdf".to_string(),
            name: Some("r.pdf".to_string()),
        });
        assert!(bc.contains("r.pdf"), "breadcrumb missing name: {}", bc);
        assert!(
            bc.contains("application/pdf"),
            "breadcrumb missing mime: {}",
            bc
        );

        let bc2 = file_breadcrumb(&FileType::Url {
            url: "https://example.com/d.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            name: None,
        });
        assert!(bc2.contains("application/pdf"));
        assert!(bc2.contains("https://example.com/d.pdf"));
    }
}

#[cfg(test)]
mod content_filter_chunk_tests {
    use super::is_content_filter_annotation;

    #[test]
    fn azure_annotation_chunk_is_skipped() {
        let chunk = r#"{"choices":[{"content_filter_offsets":{"check_offset":15236,"start_offset":14997,"end_offset":15236},"content_filter_results":{"hate":{"filtered":false,"severity":"safe"},"violence":{"filtered":false,"severity":"safe"}},"finish_reason":null,"index":0}],"created":0,"id":"","model":"","object":""}"#;
        assert!(is_content_filter_annotation(chunk));
    }

    #[test]
    fn real_content_and_other_errors_are_kept() {
        let delta = r#"{"choices":[{"delta":{"content":"hi"},"content_filter_results":{},"index":0}],"id":"x","object":"chat.completion.chunk"}"#;
        assert!(!is_content_filter_annotation(delta));
        assert!(!is_content_filter_annotation(r#"{"choices":[]}"#));
        assert!(!is_content_filter_annotation(
            r#"{"error":{"message":"bad"}}"#
        ));
        assert!(!is_content_filter_annotation("not json"));
    }
}
