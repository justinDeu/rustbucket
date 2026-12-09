use crate::credential::{
    Credential, CredentialSource, add_extra_headers, credential_headers, put_header,
    send_with_credential,
};
use crate::error::{ProviderError, ProviderErrorKind};
use crate::kinds::HttpOptions;
use crate::model_text;
use crate::openai_models::{self, ServedModel};
use crate::openai_usage;
use crate::sse::{PumpEnd, SseEvent, SseReader, pump};
use crate::transport;
use crate::{
    ChannelStream, FormatGate, ImageBytes, JsonSchemaFormat, ModelList, ModelListing, Provider,
    ProviderEvent, ProviderEventStream, ProviderMessage, ProviderRequest, ReasoningEffort,
    ReasoningReplay, ResponseFormatSupport, StopReason, SubscriptionUsage, Usage,
    cache_creation_or_uncached_remainder, rejected_response_format,
};
use anyhow::Result;
use async_trait::async_trait;
use rb_schema::transcript::{ContentBlock, ImageRef, Role};
use reqwest_middleware::ClientWithMiddleware;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Where the ChatGPT backend lives unless a provider entry says otherwise.
pub const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api";

/// Names this provider in error messages.
const PROVIDER: &str = "OpenAI";

type EventSender = mpsc::UnboundedSender<Result<ProviderEvent>>;

#[derive(Clone, Debug)]
pub struct OpenAiProvider {
    /// The provider entry's name, which keys its served-model cache.
    name: String,
    /// The backend root, without a trailing slash.
    base_url: String,
    /// Holds the cache of the models the backend serves, when there is one.
    cache_dir: Option<PathBuf>,
    creds: Arc<dyn CredentialSource>,
    /// Streams model responses. Retries are the caller's job (see
    /// [`transport::streaming_client`]).
    client: reqwest::Client,
    /// Fetches the model list and subscription usage, small requests the
    /// middleware may retry.
    small_client: ClientWithMiddleware,
    http: HttpOptions,
    headers: BTreeMap<String, String>,
    /// Remembers a `text.format` the backend refused with a 400.
    format: FormatGate,
}

impl OpenAiProvider {
    pub fn new(
        name: String,
        base_url: Option<&str>,
        cache_dir: Option<PathBuf>,
        creds: Arc<dyn CredentialSource>,
        headers: BTreeMap<String, String>,
        http: &HttpOptions,
    ) -> Self {
        Self {
            name,
            base_url: base_url
                .unwrap_or(DEFAULT_BASE_URL)
                .trim_end_matches('/')
                .to_string(),
            cache_dir,
            creds,
            client: http.streaming_client(),
            small_client: http.retrying_client(),
            http: http.clone(),
            headers,
            format: FormatGate::default(),
        }
    }

    fn responses_url(&self) -> String {
        format!("{}/codex/responses", self.base_url)
    }

    /// What the backend said about `model` when the model list was last
    /// fetched: which efforts it takes and whether it takes a reasoning
    /// summary.
    fn served(&self, model: &str) -> Option<ServedModel> {
        openai_models::find_served_model(self.cache_dir.as_deref()?, model)
    }

    /// The headers the backend wants: the credential, who sends the request,
    /// which account it is for and which conversation.
    fn headers(
        &self,
        credential: &Credential,
        session_id: Option<&str>,
    ) -> Result<reqwest::header::HeaderMap, ProviderError> {
        let mut headers = credential_headers(credential, None)?;
        put_header(&mut headers, "originator", "rustbucket", false)?;
        // The backend routes a conversation's requests to its prompt cache
        // by these, as the codex CLI sends them for a top-level thread.
        if let Some(id) = session_id {
            put_header(&mut headers, "session-id", id, false)?;
            put_header(&mut headers, "thread-id", id, false)?;
            put_header(&mut headers, "x-client-request-id", id, false)?;
        }
        if let Credential::Bearer {
            account_id: Some(account_id),
            ..
        } = credential
        {
            put_header(&mut headers, "ChatGPT-Account-Id", account_id, false)?;
        }
        add_extra_headers(&mut headers, &self.headers)?;
        Ok(headers)
    }

    /// Send `body` and wait for the response head.
    async fn post(
        &self,
        request: &ProviderRequest,
        body: &Value,
        url: &str,
        stream: crate::transport::StreamOptions,
    ) -> std::result::Result<reqwest::Response, ProviderError> {
        let response = send_with_credential(PROVIDER, self.creds.as_ref(), stream, |credential| {
            Ok(self
                .client
                .post(url)
                .headers(self.headers(credential, request.session_id.as_deref())?)
                .json(body))
        })
        .await?;
        transport::ensure_success(PROVIDER, response).await
    }
}

/// What a 400 that refuses the structured-output parameter names. OpenAI's
/// wording is `Unsupported parameter: 'text.format'` / `Unknown parameter:
/// 'text.format'`; other Responses deployments name the format itself.
const TEXT_FORMAT_NEEDLES: &[&str] = &["text.format", "text_format", "json_schema"];

#[async_trait]
impl Provider for OpenAiProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let served = self.served(&request.model);
        // A backend that has refused `text.format` never sees it again, so
        // its requests keep the reply-shape contract in prompt text.
        let format = (!self.format.rejected())
            .then(|| request.response_format.clone())
            .flatten();
        let mut body = build_codex_body(&request, served.as_ref(), format.as_ref());

        tracing::info!(model = %request.model, "sending request to OpenAI Codex");
        let url = self.responses_url();
        let stream = self.http.stream.for_request(&request.transport);
        let response = match self.post(&request, &body, &url, stream).await {
            Ok(response) => response,
            Err(error) => {
                if format.is_none() || !rejected_response_format(&error, TEXT_FORMAT_NEEDLES) {
                    return Err(error.into());
                }
                if self.format.mark_rejected() {
                    tracing::info!(
                        "the backend refused the structured-output parameter; \
                         sending the rest of this daemon's requests without it"
                    );
                }
                body = build_codex_body(&request, served.as_ref(), None);
                self.post(&request, &body, &url, stream).await?
            }
        };

        let (tx, rx) = mpsc::unbounded_channel::<Result<ProviderEvent>>();
        let idle_timeout = stream.idle_timeout;

        tokio::spawn(async move {
            if let Err(err) = parse_codex_sse(response, &tx, idle_timeout).await {
                let _ = tx.send(Err(err));
            }
        });

        Ok(Box::pin(ChannelStream::new(rx)))
    }

    /// The Responses API takes the schema as `text.format`, so a request
    /// that carries one is enforced unless the backend has refused it.
    fn response_format_support(&self, _model: &str) -> ResponseFormatSupport {
        if self.format.rejected() {
            ResponseFormatSupport::None
        } else {
            ResponseFormatSupport::Schema
        }
    }

    async fn subscription_usage(&self) -> Result<Option<SubscriptionUsage>> {
        // Best-effort: errors propagate to the caller, which treats them as
        // non-fatal (logged, turn unaffected).
        let headers = self.headers(&self.creds.credential().await?, None)?;
        let usage = openai_usage::fetch(&self.small_client, &self.base_url, headers).await?;
        Ok(Some(usage))
    }

    /// The models the backend serves this account, with their context
    /// windows. Fails soft: with no sign-in, or on any error, the static
    /// registry filter stays in effect.
    async fn list_models(&self) -> ModelListing {
        if !self.creds.availability().is_available() {
            tracing::debug!(provider = %self.name, "skipping codex model list (not signed in)");
            return ModelListing::Unavailable;
        }
        let headers = match self.creds.credential().await {
            Ok(credential) => match self.headers(&credential, None) {
                Ok(headers) => headers,
                Err(error) => {
                    tracing::warn!(provider = %self.name, error = %error, "cannot build the codex model list request");
                    return ModelListing::Unavailable;
                }
            },
            Err(error) => {
                tracing::warn!(provider = %self.name, error = %error, "no credential for the codex model list");
                return ModelListing::Unavailable;
            }
        };
        let fetched = openai_models::fetch(&self.small_client, &self.base_url, headers).await;
        let models = match fetched {
            Ok(models) if !models.is_empty() => models,
            Ok(_) => {
                tracing::warn!(provider = %self.name, "codex model list came back empty; cache unchanged");
                return ModelListing::Unavailable;
            }
            Err(error) => {
                tracing::warn!(provider = %self.name, error = %error, "codex model list failed; keeping the fallback");
                return ModelListing::Unavailable;
            }
        };
        if let Some(cache_dir) = &self.cache_dir
            && let Err(error) = openai_models::save_served_cache(cache_dir, &self.name, &models)
        {
            tracing::warn!(provider = %self.name, error = %error, "failed to persist the served-model cache");
        }
        ModelListing::Listed(ModelList {
            slugs: openai_models::served_slugs(&models),
            context_windows: openai_models::served_context_windows(&models),
        })
    }
}

/// Join the request's system blocks into the Codex `instructions` string.
fn build_codex_instructions(req: &ProviderRequest) -> String {
    let mut instructions = String::new();
    for block in &req.system {
        if !instructions.is_empty() {
            instructions.push_str("\n\n");
        }
        instructions.push_str(&block.text);
    }
    instructions
}

/// Append the Codex `input` item for one `Role::User` transcript message.
fn append_codex_user_message(input: &mut Vec<Value>, msg: &ProviderMessage, images: &ImageBytes) {
    let mut content_items: Vec<Value> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                content_items.push(json!({"type": "input_text", "text": text}));
            }
            ContentBlock::FileMention { .. } => {
                if let Some(rendered) = model_text::file_mention(block) {
                    content_items.push(json!({"type": "input_text", "text": rendered}));
                }
            }
            ContentBlock::MonitorNotice { .. } => {
                if let Some(rendered) = model_text::monitor_notice(block) {
                    content_items.push(json!({"type": "input_text", "text": rendered}));
                }
            }
            ContentBlock::JobNotice { .. } => {
                if let Some(rendered) = model_text::job_notice(block) {
                    content_items.push(json!({"type": "input_text", "text": rendered}));
                }
            }
            ContentBlock::AgentNotice { .. } => {
                if let Some(rendered) = model_text::agent_notice(block) {
                    content_items.push(json!({"type": "input_text", "text": rendered}));
                }
            }
            ContentBlock::ResourceMention { .. } => {
                if let Some(rendered) = model_text::resource_mention(block) {
                    content_items.push(json!({"type": "input_text", "text": rendered}));
                }
            }
            ContentBlock::SkillInvocation { prompt, .. } => {
                content_items.push(json!({"type": "input_text", "text": prompt}));
            }
            ContentBlock::Image(image) => {
                content_items
                    .push(json!({"type": "input_text", "text": model_text::image_label(image)}));
                content_items.push(codex_image_item(image, images));
            }
            // Reasoning and calls are the model's; results ride on tool
            // messages and reminders on note messages.
            ContentBlock::Thinking { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::ToolResult { .. }
            | ContentBlock::Reminder { .. } => {}
            // Boundaries ride on system messages, which never reach a provider.
            ContentBlock::Compaction { .. }
            | ContentBlock::OutputsCleared { .. }
            | ContentBlock::CommandNotice { .. } => {}
            // A block a newer build wrote: nothing this driver can send.
            ContentBlock::Unknown(_) => {}
        }
    }
    if !content_items.is_empty() {
        input.push(json!({"type": "message", "role": "user", "content": content_items}));
    }
}

/// The `input_image` part for `image`, or an `input_text` part saying why
/// not.
fn codex_image_item(image: &ImageRef, images: &ImageBytes) -> Value {
    match images.get(&image.hash) {
        Some(bytes) => json!({
            "type": "input_image",
            "image_url": model_text::image_data_url(image, bytes),
        }),
        None => json!({"type": "input_text", "text": model_text::image_unavailable(image)}),
    }
}

/// Append the note message at `index` as a `developer` message item in its
/// place, one `input_text` part per reminder. A note that quotes untrusted
/// text is a `user` item instead, so the model does not rank it above the
/// user.
fn append_codex_note(
    input: &mut Vec<Value>,
    messages: &[ProviderMessage],
    index: usize,
    names: &HashMap<&str, &str>,
) {
    if model_text::note_is_spent(messages, index) {
        return;
    }
    let parts: Vec<Value> = model_text::note_texts(&messages[index], names)
        .into_iter()
        .map(|text| json!({"type": "input_text", "text": text}))
        .collect();
    if !parts.is_empty() {
        let role = if model_text::note_is_untrusted(&messages[index]) {
            "user"
        } else {
            "developer"
        };
        input.push(json!({"type": "message", "role": role, "content": parts}));
    }
}

/// Append the Codex `input` items for one `Role::Assistant` transcript
/// message. Text accumulates into an `assistant` item which is flushed ahead
/// of each `function_call`, preserving interleaving order.
fn append_codex_assistant_message(input: &mut Vec<Value>, msg: &ProviderMessage) {
    let mut content_items: Vec<Value> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                content_items.push(json!({"type": "output_text", "text": text}));
            }
            ContentBlock::Thinking {
                replay:
                    Some(ReasoningReplay::OpenaiReasoning {
                        id,
                        summary,
                        encrypted_content: Some(encrypted_content),
                    }),
                ..
            } => {
                // The reasoning item goes back in its place, ahead of the
                // calls it led to. Responses are not stored, so the item
                // resolves only through its encrypted content.
                if !content_items.is_empty() {
                    input.push(assistant_message(std::mem::take(&mut content_items)));
                }
                input.push(codex_reasoning_item(
                    id.as_deref(),
                    summary,
                    encrypted_content,
                ));
            }
            // Reasoning from another provider, or cut off before the item
            // finished, cannot be sent back.
            ContentBlock::Thinking { .. } => {}
            ContentBlock::ToolUse {
                id,
                name,
                input: args,
                ..
            } => {
                if !content_items.is_empty() {
                    input.push(assistant_message(std::mem::take(&mut content_items)));
                }
                input.push(json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": args.to_string(),
                }));
            }
            ContentBlock::ToolResult { .. } => {}
            ContentBlock::FileMention { .. } => {}
            ContentBlock::SkillInvocation { .. } => {}
            ContentBlock::MonitorNotice { .. } => {}
            // Boundaries ride on system messages, which never reach a provider.
            ContentBlock::Compaction { .. }
            | ContentBlock::OutputsCleared { .. }
            | ContentBlock::CommandNotice { .. } => {}
            ContentBlock::JobNotice { .. } => {}
            ContentBlock::AgentNotice { .. } => {}
            // Resource mentions only ride on user messages.
            ContentBlock::ResourceMention { .. } => {}
            // Reminders only ride on note messages.
            ContentBlock::Reminder { .. } => {}
            // Images only ride on user messages and tool results.
            ContentBlock::Image(_) => {}
            // A block a newer build wrote: nothing this driver can send.
            ContentBlock::Unknown(_) => {}
        }
    }
    if !content_items.is_empty() {
        input.push(assistant_message(content_items));
    }
}

fn assistant_message(content: Vec<Value>) -> Value {
    json!({"type": "message", "role": "assistant", "content": content})
}

/// Append the Codex `function_call_output` items for one `Role::Tool`
/// transcript message.
///
/// A result with images has an `output` that is a list of `input_text` and
/// `input_image` parts, as the codex CLI sends the result of `view_image`.
fn append_codex_tool_results(input: &mut Vec<Value>, msg: &ProviderMessage, images: &ImageBytes) {
    for block in &msg.content {
        match block {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                cleared_at,
                images: result_images,
                ..
            } => {
                let text = model_text::tool_output(output, *cleared_at);
                let output = if result_images.is_empty() || cleared_at.is_some() {
                    Value::from(text)
                } else {
                    let mut parts = vec![json!({"type": "input_text", "text": text})];
                    for image in result_images {
                        parts.push(
                            json!({"type": "input_text", "text": model_text::image_label(image)}),
                        );
                        parts.push(codex_image_item(image, images));
                    }
                    Value::Array(parts)
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_use_id,
                    "output": output,
                }));
            }
            // A tool message carries results and nothing else.
            ContentBlock::Text { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::ToolUse { .. }
            | ContentBlock::FileMention { .. }
            | ContentBlock::SkillInvocation { .. }
            | ContentBlock::MonitorNotice { .. }
            | ContentBlock::Compaction { .. }
            | ContentBlock::OutputsCleared { .. }
            | ContentBlock::CommandNotice { .. }
            | ContentBlock::JobNotice { .. }
            | ContentBlock::AgentNotice { .. }
            | ContentBlock::ResourceMention { .. }
            | ContentBlock::Reminder { .. }
            | ContentBlock::Image(_)
            | ContentBlock::Unknown(_) => {}
        }
    }
}

/// Build the Codex `tools` array from the request's tool descriptors.
fn build_codex_tools(req: &ProviderRequest) -> Vec<Value> {
    let mut tool_specs: Vec<Value> = Vec::new();
    for tool in &req.tools {
        tool_specs.push(json!({
            "type": "function",
            "name": tool.name,
            "description": tool.description,
            "strict": false,
            "parameters": tool.input_schema,
        }));
    }
    tool_specs
}

/// A Responses API `reasoning` input item, shaped as the API returned it.
fn codex_reasoning_item(id: Option<&str>, summary: &[String], encrypted_content: &str) -> Value {
    let summary: Vec<Value> = summary
        .iter()
        .map(|text| json!({"type": "summary_text", "text": text}))
        .collect();
    let mut item = json!({
        "type": "reasoning",
        "summary": summary,
        "encrypted_content": encrypted_content,
    });
    if let Some(id) = id {
        item["id"] = Value::from(id);
    }
    item
}

/// The `reasoning.effort` levels in rising order, as the Responses API
/// names them.
const CODEX_EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Levels assumed when the backend has not listed a model's levels: the
/// ones every Codex reasoning model has accepted.
const CODEX_SAFE_EFFORTS: [&str; 3] = ["low", "medium", "high"];

/// The `reasoning.effort` to send: the level the model supports that is
/// nearest to `effort`, the lower one on a tie. `supported` is the model's
/// served list. When empty, only the levels every model takes are used.
fn codex_effort(effort: ReasoningEffort, supported: &[String]) -> &'static str {
    let wanted = match effort {
        ReasoningEffort::Off => "none",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::Xhigh => "xhigh",
        ReasoningEffort::Max => "max",
    };
    let rank = |name: &str| CODEX_EFFORTS.iter().position(|level| *level == name);
    let target = rank(wanted).unwrap_or(0);
    let accepted = |level: &str| {
        if supported.is_empty() {
            CODEX_SAFE_EFFORTS.contains(&level)
        } else {
            supported.iter().any(|s| s == level)
        }
    };
    CODEX_EFFORTS
        .into_iter()
        .filter(|level| accepted(level))
        .min_by_key(|level| rank(level).unwrap_or(0).abs_diff(target))
        .unwrap_or("medium")
}

/// The `reasoning` object for a request, as the codex CLI sends it: the
/// effort, and `summary: "auto"` unless the model rejects a summary.
fn codex_reasoning(effort: ReasoningEffort, served: Option<&ServedModel>) -> Value {
    let supported = served.map(|m| m.reasoning_levels.as_slice()).unwrap_or(&[]);
    let mut reasoning = json!({"effort": codex_effort(effort, supported)});
    if served.and_then(|m| m.reasoning_summaries) != Some(false) {
        reasoning["summary"] = Value::from("auto");
    }
    reasoning
}

pub fn build_codex_body(
    req: &ProviderRequest,
    served: Option<&ServedModel>,
    format: Option<&JsonSchemaFormat>,
) -> Value {
    let instructions = build_codex_instructions(req);

    let names = model_text::tool_names(&req.messages);
    let mut input: Vec<Value> = Vec::new();
    for (index, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::User => append_codex_user_message(&mut input, msg, &req.images),
            Role::Assistant => append_codex_assistant_message(&mut input, msg),
            Role::Tool => append_codex_tool_results(&mut input, msg, &req.images),
            Role::System => {}
            Role::Note => append_codex_note(&mut input, &req.messages, index, &names),
        }
    }

    let tool_specs = build_codex_tools(req);
    // The codex CLI asks for parallel calls on every turn, which carries
    // tools, and not on a request without tools, such as a compaction.
    let parallel_tool_calls = !tool_specs.is_empty();

    let mut body = json!({
        "model": req.model,
        "instructions": instructions,
        "input": input,
        "tools": tool_specs,
        "tool_choice": "auto",
        "parallel_tool_calls": parallel_tool_calls,
        "store": false,
        "stream": true,
        "reasoning": codex_reasoning(req.reasoning_effort, served),
        // Responses are not stored, so reasoning can only be carried into
        // the next request of a tool loop in encrypted form.
        "include": ["reasoning.encrypted_content"],
    });
    if let Some(verbosity) = served.and_then(|m| m.verbosity.as_deref()) {
        body["text"] = json!({"verbosity": verbosity});
    }
    // The Responses API's structured output: the schema under `text.format`,
    // merged with the `verbosity` a served model may also ask for.
    if let Some(format) = format {
        let mut text = body
            .get("text")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        text.insert(
            "format".to_string(),
            json!({
                "type": "json_schema",
                "name": format.name,
                "schema": format.schema,
                "strict": format.strict,
            }),
        );
        body["text"] = Value::Object(text);
    }
    if let Some(id) = &req.session_id {
        body["prompt_cache_key"] = json!(id);
    }
    // Codex Responses API rejects both `temperature` and `max_output_tokens`
    // outright. Drop them regardless of what the caller set.
    let _ = req.temperature;
    let _ = req.max_tokens;

    body
}

/// Parser state for one streamed response.
#[derive(Default)]
struct CodexStream {
    /// Output item id to tool call id, for the calls announced so far.
    item_to_call_id: HashMap<String, String>,
    /// Output item ids whose arguments arrived as deltas.
    args_streamed: HashSet<String>,
    /// Message item ids whose text arrived as deltas.
    text_streamed: HashSet<String>,
    summary_parts: HashMap<String, u64>,
    last_reasoning_part: Option<(String, u64)>,
    saw_function_call: bool,
    usage: Option<Usage>,
    /// `response.status` from the terminal event. `None` until the response
    /// has ended.
    final_status: Option<String>,
    /// Why an incomplete response stopped (`incomplete_details.reason`).
    incomplete_reason: Option<String>,
    /// `response.end_turn` from the terminal event. `Some(false)` asks for
    /// the conversation to be sent back so the model can go on.
    end_turn: Option<bool>,
}

pub async fn parse_codex_sse(
    response: reqwest::Response,
    tx: &EventSender,
    idle_timeout: Option<Duration>,
) -> Result<()> {
    let _ = tx.send(Ok(ProviderEvent::MessageStart));

    let mut reader = SseReader::new(Box::pin(response.bytes_stream()), PROVIDER, idle_timeout);
    let mut state = CodexStream::default();
    let end = pump(&mut reader, tx, |event| state.handle(&event, tx)).await?;
    if end == PumpEnd::ConsumerGone {
        return Ok(());
    }

    // Every response ends with `response.completed` or `response.incomplete`
    // (failures are raised as errors above). A body that ends without one
    // was cut off, and must not pass for a finished reply.
    let Some(final_status) = state.final_status else {
        return Err(ProviderError::incomplete_stream(PROVIDER).into());
    };

    let stop_reason = if state.saw_function_call {
        StopReason::ToolUse
    } else {
        match final_status.as_str() {
            // The codex CLI sends the conversation back when the model says
            // its turn is not over, or when the backend interrupted it.
            "completed" if state.end_turn == Some(false) => StopReason::PauseTurn,
            "completed" => StopReason::EndTurn,
            // Only the output limit is a plain truncation. Any other reason
            // (a content filter, say) is passed on by name.
            "incomplete" => match state.incomplete_reason.as_deref() {
                Some("interrupted") => StopReason::PauseTurn,
                None | Some("max_output_tokens") => StopReason::MaxTokens,
                Some(reason) => StopReason::Other(reason.to_string()),
            },
            other => StopReason::Other(other.to_string()),
        }
    };
    let _ = tx.send(Ok(ProviderEvent::MessageStop {
        stop_reason,
        usage: state.usage,
    }));

    Ok(())
}

impl CodexStream {
    /// Apply one server-sent event. Returns `true` on the event that ends
    /// the response.
    fn handle(&mut self, event: &SseEvent, tx: &EventSender) -> Result<bool> {
        if event.is_done_sentinel() {
            return Ok(false);
        }
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
            return Ok(false);
        };
        let Some(event_type) = value.get("type").and_then(|v| v.as_str()) else {
            return Ok(false);
        };

        match event_type {
            "response.output_text.delta" => {
                if let Some(item_id) = value.get("item_id").and_then(Value::as_str) {
                    self.text_streamed.insert(item_id.to_string());
                }
                handle_codex_text_delta(&value, tx)
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                handle_codex_reasoning_delta(self, &value, tx)
            }
            "response.reasoning_summary_part.added" => {
                if let Some(index) = value.get("summary_index").and_then(Value::as_u64) {
                    self.summary_parts.insert(reasoning_item_key(&value), index);
                }
            }
            "response.output_item.added" => self.output_item_added(&value, tx),
            "response.function_call_arguments.delta" => self.function_call_args_delta(&value, tx),
            "response.output_item.done" => self.output_item_done(&value, tx),
            // `response.incomplete` ends a response that was cut short. It
            // has the same shape as `response.completed`, with status
            // "incomplete" and the reason in `incomplete_details`.
            "response.completed" | "response.incomplete" => {
                let default_status = event_type.trim_start_matches("response.");
                self.response_ended(&value, default_status);
                return Ok(true);
            }
            "response.failed" | "error" => {
                // The full payload goes to the daemon log. The client gets
                // one line.
                tracing::error!(
                    payload = %serde_json::to_string(&value).unwrap_or_default(),
                    "Codex stream reported a failure"
                );
                return Err(CodexFailure::from_event(&value).into_error().into());
            }
            _ => {}
        }

        Ok(false)
    }

    fn response_ended(&mut self, value: &Value, default_status: &str) {
        let response = value.get("response");
        let status = response
            .and_then(|r| r.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or(default_status);
        self.final_status = Some(status.to_string());
        self.incomplete_reason = response
            .and_then(|r| r.get("incomplete_details"))
            .and_then(|d| d.get("reason"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        self.end_turn = response
            .and_then(|r| r.get("end_turn"))
            .and_then(Value::as_bool);
        if let Some(usage) = response.and_then(|r| r.get("usage")) {
            self.usage = Some(parse_codex_usage(usage));
        }
    }

    fn output_item_added(&mut self, value: &Value, tx: &EventSender) {
        if let Some(item) = value.get("item").filter(|item| is_function_call(item)) {
            self.start_function_call(item, tx);
        }
    }

    /// Announce a function call and remember which output item it is.
    /// Returns the tool call id.
    fn start_function_call(&mut self, item: &Value, tx: &EventSender) -> String {
        let text = |name: &str| item.get(name).and_then(|v| v.as_str()).unwrap_or("");
        let item_id = text("id").to_string();
        let call_id = match text("call_id") {
            "" => item_id.clone(),
            call_id => call_id.to_string(),
        };
        if !item_id.is_empty() {
            self.item_to_call_id.insert(item_id, call_id.clone());
        }
        self.saw_function_call = true;
        let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
            id: call_id.clone(),
            name: text("name").to_string(),
        }));
        call_id
    }

    fn function_call_args_delta(&mut self, value: &Value, tx: &EventSender) {
        let item_id = value.get("item_id").and_then(|v| v.as_str()).unwrap_or("");
        if let Some(delta) = value.get("delta").and_then(|v| v.as_str())
            && let Some(call_id) = self.item_to_call_id.get(item_id).cloned()
        {
            self.args_streamed.insert(item_id.to_string());
            let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                id: call_id,
                partial_json: delta.to_string(),
            }));
        }
    }

    /// Close a function call. The finished item carries the complete
    /// arguments, and the backend is free to send them only here, with no
    /// deltas and even with no `output_item.added` first. Whatever was not
    /// streamed is taken from the item, so the tool never runs on empty
    /// input.
    fn output_item_done(&mut self, value: &Value, tx: &EventSender) {
        if let Some(item) = value
            .get("item")
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
        {
            let _ = tx.send(Ok(reasoning_done(item)));
            return;
        }
        if let Some(item) = value
            .get("item")
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        {
            self.message_done(item, tx);
            return;
        }
        let Some(item) = value.get("item").filter(|item| is_function_call(item)) else {
            return;
        };
        let item_id = item.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let call_id = match self.item_to_call_id.remove(item_id) {
            Some(call_id) => call_id,
            None => self.start_function_call(item, tx),
        };
        self.item_to_call_id.remove(item_id);
        if !self.args_streamed.remove(item_id)
            && let Some(arguments) = item.get("arguments").and_then(|v| v.as_str())
            && !arguments.is_empty()
        {
            let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                id: call_id.clone(),
                partial_json: arguments.to_string(),
            }));
        }
        let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id: call_id }));
    }
}

impl CodexStream {
    /// The finished message item holds the whole text. The backend may send
    /// it with no deltas, and the codex CLI reads the reply from this item,
    /// so text not streamed is taken from here.
    fn message_done(&mut self, item: &Value, tx: &EventSender) {
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        if self.text_streamed.remove(item_id) {
            return;
        }
        let text: String = item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("output_text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect();
        if !text.is_empty() {
            let _ = tx.send(Ok(ProviderEvent::TextDelta { text }));
        }
    }
}

/// Joins the parts of a reasoning summary for display.
const SUMMARY_SEPARATOR: &str = "\n\n";

/// A finished `reasoning` output item as a `ThinkingDone`: the summary to
/// read, and the item to send back.
fn reasoning_done(item: &Value) -> ProviderEvent {
    let texts = |field: &str| -> Vec<String> {
        item.get(field)
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let summary = texts("summary");
    // Models that return raw reasoning text put it in `content`.
    let text = if summary.is_empty() {
        texts("content").concat()
    } else {
        summary.join(SUMMARY_SEPARATOR)
    };
    let field = |name: &str| item.get(name).and_then(Value::as_str).map(str::to_string);
    ProviderEvent::ThinkingDone {
        text,
        signature: None,
        replay: Some(ReasoningReplay::OpenaiReasoning {
            id: field("id"),
            summary,
            encrypted_content: field("encrypted_content"),
        }),
    }
}

fn is_function_call(item: &Value) -> bool {
    item.get("type").and_then(|v| v.as_str()) == Some("function_call")
}

/// Failure codes no retry can fix, as the codex CLI lists them.
const CODEX_FINAL_CODES: [&str; 11] = [
    "context_length_exceeded",
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "usage_not_included",
    "cyber_policy",
    "bio_policy",
    "misalignment_policy_violation",
    "invalid_prompt",
    "content_filter",
];

/// The salient fields of a Codex failure event's error object.
struct CodexFailure {
    code: Option<String>,
    message: Option<String>,
}

impl CodexFailure {
    /// Extract the error from a `response.failed` event
    /// (`response.error.{code,message}`) or a bare `error` event (the same
    /// fields under `error`, or at the top level).
    fn from_event(value: &Value) -> Self {
        let error = value
            .get("response")
            .and_then(|r| r.get("error"))
            .or_else(|| value.get("error"))
            .filter(|e| e.is_object())
            .unwrap_or(value);
        let field = |name: &str| error.get(name).and_then(|v| v.as_str()).map(str::to_string);
        Self {
            code: field("code"),
            message: field("message"),
        }
    }

    /// Render one concise, client-facing line.
    fn to_message(&self) -> String {
        let message = self.message.as_deref().unwrap_or("");
        match self.code.as_deref() {
            Some("context_length_exceeded") => {
                let mut out = "Context window exceeded: the request no longer fits in the \
                     model's context window. Start a new session or trim the conversation."
                    .to_string();
                if !message.is_empty() {
                    out.push(' ');
                    out.push_str(message);
                }
                out
            }
            Some(code) => format!("Provider request failed ({code}): {message}"),
            None if !message.is_empty() => format!("Provider request failed: {message}"),
            None => "Provider request failed (no error detail provided)".to_string(),
        }
    }

    /// The failure as a classified error, so a rate limit or a server fault
    /// reported inside the stream is retried like its HTTP-status twin.
    fn into_error(self) -> ProviderError {
        let mut error = ProviderError::from_stream_error(self.code.as_deref(), self.to_message());
        // The codex CLI retries every failure it does not know to be final,
        // a missing code included.
        if error.kind == ProviderErrorKind::Fatal
            && !self
                .code
                .as_deref()
                .is_some_and(|code| CODEX_FINAL_CODES.contains(&code))
        {
            error.kind = ProviderErrorKind::Server;
        }
        if error.kind.is_transient() {
            error.retry_after = self.message.as_deref().and_then(retry_delay_from_message);
        }
        error
    }
}

/// The wait a rate-limit message asks for, as in "Please try again in
/// 1.898s" or "try again in 28ms". The backend states the delay in the text
/// of the error, not in a header.
fn retry_delay_from_message(message: &str) -> Option<Duration> {
    let lower = message.to_ascii_lowercase();
    let rest = lower.split("try again in ").nth(1)?;
    let number_len = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let value: f64 = rest[..number_len].parse().ok()?;
    let unit = rest[number_len..].trim_start();
    let secs = if unit.starts_with("ms") {
        value / 1000.0
    } else if unit.starts_with('s') {
        value
    } else {
        return None;
    };
    Duration::try_from_secs_f64(secs).ok()
}

fn handle_codex_text_delta(value: &Value, tx: &EventSender) {
    if let Some(delta) = value.get("delta").and_then(|v| v.as_str()) {
        let _ = tx.send(Ok(ProviderEvent::TextDelta {
            text: delta.to_string(),
        }));
    }
}

fn reasoning_item_key(value: &Value) -> String {
    value
        .get("item_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            value
                .get("output_index")
                .and_then(Value::as_u64)
                .map(|index| format!("output:{index}"))
        })
        .unwrap_or_default()
}

fn handle_codex_reasoning_delta(state: &mut CodexStream, value: &Value, tx: &EventSender) {
    let Some(delta) = value
        .get("delta")
        .and_then(Value::as_str)
        .filter(|delta| !delta.is_empty())
    else {
        return;
    };
    let item = reasoning_item_key(value);
    let index = value
        .get("summary_index")
        .and_then(Value::as_u64)
        .or_else(|| state.summary_parts.get(&item).copied())
        .unwrap_or(0);
    state.summary_parts.insert(item.clone(), index);
    let part = (item, index);
    // Some streams omit part-added events. Boundaries must follow the actual
    // text's index, and must also survive separate reasoning output items.
    let text = if state
        .last_reasoning_part
        .as_ref()
        .is_some_and(|last| last != &part)
    {
        format!("{SUMMARY_SEPARATOR}{delta}")
    } else {
        delta.to_string()
    };
    state.last_reasoning_part = Some(part);
    let _ = tx.send(Ok(ProviderEvent::ThinkingDelta { text }));
}

fn parse_codex_usage(usage: &Value) -> Usage {
    let input_tokens = usage
        .get("input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let output_tokens = usage
        .get("output_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let input_details = usage.get("input_tokens_details");
    let cache_read_tokens = input_details
        .and_then(|v| v.get("cached_tokens"))
        .or_else(|| usage.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .map(|n| n as u32);
    let (cache_creation_tokens, cache_creation_estimated) = cache_creation_or_uncached_remainder(
        input_details
            .and_then(|v| v.get("cache_creation_tokens"))
            .or_else(|| input_details.and_then(|v| v.get("cache_write_tokens")))
            .or_else(|| usage.get("cache_creation_tokens"))
            .or_else(|| usage.get("cache_write_tokens"))
            .and_then(|v| v.as_u64())
            .map(|n| n as u32),
        input_details
            .and_then(|v| v.get("uncached_tokens"))
            .or_else(|| usage.get("uncached_tokens"))
            .and_then(|v| v.as_u64())
            .map(|n| n as u32),
        cache_read_tokens,
        input_tokens,
    );
    let reasoning_tokens = usage
        .get("output_tokens_details")
        .and_then(|v| v.get("reasoning_tokens"))
        .and_then(|v| v.as_u64())
        .map(|n| n as u32);

    Usage {
        input_tokens,
        output_tokens,
        cache_creation_tokens,
        cache_creation_estimated,
        cache_read_tokens,
        reasoning_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderMessage, ProviderRequest, ReasoningEffort, SystemBlock};
    use rb_schema::tool::{Concurrency, ToolCategory, ToolDescriptor};
    use rb_schema::transcript::{ContentBlock, Role};

    fn make_request() -> ProviderRequest {
        ProviderRequest {
            model: "codex-model".to_string(),
            system: vec![SystemBlock {
                text: "You are a helpful assistant.".to_string(),
                cache: false,
            }],
            messages: vec![
                ProviderMessage {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "What is 2+2?".to_string(),
                    }],
                },
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "4".to_string(),
                    }],
                },
                ProviderMessage {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "Thanks".to_string(),
                    }],
                },
            ],
            tools: vec![ToolDescriptor {
                name: "read_file".to_string(),
                description: "Reads a file".to_string(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }),
                category: ToolCategory::Read,
                permission: rb_schema::tool::ToolPermissionSpec {
                    category: ToolCategory::Read,
                    params: vec![rb_schema::tool::PermissionParamSpec::Path {
                        name: "path".to_string(),
                        access: "read".to_string(),
                    }],
                },
                concurrency: Concurrency::Exclusive,
            }],
            max_tokens: Some(1024),
            temperature: Some(0.7),
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        }
    }

    #[test]
    fn codex_body_maps_the_basic_request() {
        let req = make_request();
        let body = build_codex_body(&req, None, None);
        assert_eq!(body["model"], "codex-model");
        assert_eq!(body["instructions"], "You are a helpful assistant.");

        // Codex rejects both limits; the builder must omit them.
        assert!(body.get("temperature").is_none());
        assert!(body.get("max_output_tokens").is_none());
        assert!(body.get("max_tokens").is_none());

        let input = body["input"].as_array().unwrap();
        // First element must be user role with input_text type
        let first = &input[0];
        assert_eq!(first["role"], "user");
        let content = first["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[0]["text"], "What is 2+2?");

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "read_file");
        assert_eq!(tools[0]["type"], "function");
    }

    #[test]
    fn codex_body_tool_use_and_result_round_trip() {
        let req = ProviderRequest {
            model: "m".to_string(),
            messages: vec![
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "call-1".to_string(),
                        name: "shell".to_string(),
                        input: serde_json::json!({"cmd": "ls"}),
                        preview: None,
                    }],
                },
                ProviderMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-1".to_string(),
                        output: "file.txt".to_string(),
                        is_error: false,
                        tool_name: Some("shell".to_string()),
                        input: None,
                        display: None,
                        modified_by: Vec::new(),
                        cleared_at: None,
                        images: Vec::new(),
                    }],
                },
            ],
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        };
        let body = build_codex_body(&req, None, None);
        let input = body["input"].as_array().unwrap();
        let has_fn_call = input.iter().any(|item| item["type"] == "function_call");
        let has_fn_output = input
            .iter()
            .any(|item| item["type"] == "function_call_output");
        assert!(has_fn_call, "expected function_call item in input");
        assert!(has_fn_output, "expected function_call_output item in input");
    }

    #[test]
    fn parse_codex_usage_reads_nested_cache_fields() {
        let usage = serde_json::json!({
            "input_tokens": 120,
            "output_tokens": 30,
            "input_tokens_details": {
                "cached_tokens": 80,
                "cache_creation_tokens": 40
            },
            "output_tokens_details": {
                "reasoning_tokens": 7
            }
        });

        let parsed = parse_codex_usage(&usage);
        assert_eq!(parsed.input_tokens, 120);
        assert_eq!(parsed.output_tokens, 30);
        assert_eq!(parsed.cache_read_tokens, Some(80));
        assert_eq!(parsed.cache_creation_tokens, Some(40));
        assert_eq!(parsed.reasoning_tokens, Some(7));
    }

    #[test]
    fn codex_failure_context_length_gets_human_message_and_appends_detail() {
        let value = serde_json::json!({
            "type": "response.failed",
            "response": {
                "id": "resp_123",
                "error": {
                    "code": "context_length_exceeded",
                    "message": "Your input exceeds the context window of this model."
                }
            }
        });
        let msg = CodexFailure::from_event(&value).to_message();
        assert!(msg.starts_with("Context window exceeded:"));
        assert!(msg.contains("Start a new session"));
        assert!(msg.contains("Your input exceeds the context window of this model."));
    }

    #[test]
    fn codex_failure_missing_error_object_falls_back() {
        let value = serde_json::json!({
            "type": "response.failed",
            "response": { "id": "resp_123" }
        });
        let msg = CodexFailure::from_event(&value).to_message();
        assert_eq!(msg, "Provider request failed (no error detail provided)");
    }

    #[test]
    fn codex_failure_reads_top_level_error_object() {
        let value = serde_json::json!({
            "type": "response.failed",
            "error": { "message": "something broke" }
        });
        let msg = CodexFailure::from_event(&value).to_message();
        assert_eq!(msg, "Provider request failed: something broke");
    }

    #[test]
    fn parse_codex_usage_estimates_cache_write_from_uncached_remainder() {
        let usage = serde_json::json!({
            "input_tokens": 2163,
            "input_tokens_details": {
                "cached_tokens": 1536
            },
            "output_tokens": 112,
            "output_tokens_details": {
                "reasoning_tokens": 0
            },
            "total_tokens": 2275
        });

        let parsed = parse_codex_usage(&usage);
        assert_eq!(parsed.input_tokens, 2163);
        assert_eq!(parsed.output_tokens, 112);
        assert_eq!(parsed.cache_read_tokens, Some(1536));
        assert_eq!(parsed.cache_creation_tokens, Some(627));
        assert!(parsed.cache_creation_estimated);
        assert_eq!(parsed.reasoning_tokens, Some(0));
    }

    // ---- stream parsing ---------------------------------------------------

    use crate::error::ProviderErrorKind;
    use crate::sse::test_support::{
        broken_response, chunked_response, every_two_way_split, stalled_response,
    };

    fn sse(data: Value) -> String {
        let name = data["type"].as_str().unwrap_or("message").to_string();
        format!("event: {name}\ndata: {data}\n\n")
    }

    fn text_delta(text: &str) -> String {
        sse(serde_json::json!({"type": "response.output_text.delta", "delta": text}))
    }

    fn completed(status: &str) -> String {
        sse(serde_json::json!({
            "type": format!("response.{status}"),
            "response": {
                "id": "resp_1",
                "status": status,
                "usage": {
                    "input_tokens": 2163,
                    "input_tokens_details": {"cached_tokens": 1536},
                    "output_tokens": 112,
                    "output_tokens_details": {"reasoning_tokens": 40}
                }
            }
        }))
    }

    async fn parse(
        response: reqwest::Response,
        idle_timeout: Option<Duration>,
    ) -> (Vec<ProviderEvent>, Option<anyhow::Error>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = parse_codex_sse(response, &tx, idle_timeout).await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(item) = rx.recv().await {
            events.push(item.expect("the parser reports errors through its result"));
        }
        (events, result.err())
    }

    fn text_of(events: &[ProviderEvent]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Regression: each network chunk used to be decoded on its own with
    /// `from_utf8_lossy`, so a multibyte character split across two chunks
    /// came out as replacement characters.
    #[tokio::test]
    async fn multibyte_text_survives_any_chunk_boundary() {
        let text = "café naïve 日本語 🦀 👩‍💻";
        let body = [text_delta(text), completed("completed")].concat();
        for chunks in every_two_way_split(body.as_bytes()) {
            let (events, error) = parse(chunked_response(chunks), None).await;
            assert!(error.is_none(), "unexpected error: {error:?}");
            assert_eq!(text_of(&events), text);
        }
    }

    /// Responses API `input_tokens` already includes cached tokens, so the
    /// prompt size is that figure alone.
    #[tokio::test]
    async fn completed_response_reports_usage_and_end_turn() {
        let body = [text_delta("hi"), completed("completed")].concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        let Some(ProviderEvent::MessageStop {
            stop_reason,
            usage: Some(usage),
        }) = events.last()
        else {
            panic!("expected MessageStop with usage, got {:?}", events.last());
        };
        assert!(matches!(stop_reason, StopReason::EndTurn));
        assert_eq!(usage.input_tokens, 2163);
        assert_eq!(usage.cache_read_tokens, Some(1536));
        assert_eq!(usage.output_tokens, 112);
        assert_eq!(usage.reasoning_tokens, Some(40));
        assert_eq!(usage.context_tokens(), 2163 + 112);
    }

    /// Regression: `response.incomplete` used to be ignored, so a reply cut
    /// off at the output limit was reported as a normal end of turn.
    #[tokio::test]
    async fn incomplete_response_is_reported_as_max_tokens() {
        let body = [text_delta("cut off"), completed("incomplete")].concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::MaxTokens,
                usage: Some(_),
            })
        ));
    }

    /// Regression: a body that ended early used to be reported as a finished
    /// reply, hiding a dropped connection behind a short answer.
    #[tokio::test]
    async fn stream_that_ends_before_completion_is_an_error() {
        let body = text_delta("partial");
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert_eq!(text_of(&events), "partial");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ProviderEvent::MessageStop { .. })),
            "a cut-off stream must not look finished"
        );
        let error = error.expect("early end of stream is an error");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Connection);
        assert_eq!(
            typed.message,
            "the stream from OpenAI ended before the response was complete"
        );
    }

    #[tokio::test]
    async fn connection_reset_mid_stream_is_a_connection_error() {
        let (events, error) = parse(
            broken_response(vec![text_delta("partial").into_bytes()]),
            None,
        )
        .await;
        assert_eq!(text_of(&events), "partial");
        let error = error.expect("a reset is an error");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Connection);
        assert!(typed.message.starts_with("connection to OpenAI failed"));
    }

    #[tokio::test]
    async fn failed_response_is_classified_by_its_error_code() {
        let failed = |code: &str| {
            sse(serde_json::json!({
                "type": "response.failed",
                "response": {"error": {"code": code, "message": "detail"}}
            }))
        };

        let (_, error) = parse(
            chunked_response(vec![failed("rate_limit_exceeded").into_bytes()]),
            None,
        )
        .await;
        let error = error.expect("failure surfaces");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::RateLimited);
        assert_eq!(
            typed.message,
            "Provider request failed (rate_limit_exceeded): detail"
        );

        let (_, error) = parse(
            chunked_response(vec![failed("context_length_exceeded").into_bytes()]),
            None,
        )
        .await;
        let error = error.expect("failure surfaces");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Fatal, "retrying cannot help");
        assert!(typed.message.starts_with("Context window exceeded:"));
    }

    /// Regression: a bare `error` event used to be ignored and the turn
    /// ended as an empty reply.
    #[tokio::test]
    async fn bare_error_event_is_reported() {
        let body = sse(serde_json::json!({
            "type": "error", "code": "server_error", "message": "boom"
        }));
        let (_, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        let error = error.expect("error event surfaces");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Server);
        assert_eq!(
            typed.message,
            "Provider request failed (server_error): boom"
        );
    }

    /// A rate limit reported in the stream says how long to wait in its
    /// message. That wait is what the retry uses.
    #[tokio::test]
    async fn rate_limit_message_supplies_the_retry_delay() {
        let body = sse(serde_json::json!({
            "type": "response.failed",
            "response": {"error": {
                "code": "rate_limit_exceeded",
                "message": "Rate limit reached for gpt-5.4. Please try again in 1.898s. Visit the docs."
            }}
        }));
        let (_, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        let error = error.expect("failure surfaces");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::RateLimited);
        assert_eq!(typed.retry_after, Some(Duration::from_millis(1898)));
    }

    #[test]
    fn retry_delay_is_read_from_seconds_and_milliseconds() {
        let delay = retry_delay_from_message;
        assert_eq!(
            delay("Please try again in 28ms."),
            Some(Duration::from_millis(28))
        );
        assert_eq!(
            delay("try again in 3 seconds"),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            delay("Try again in 1.5s"),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(delay("try again in 2 minutes"), None);
        assert_eq!(delay("try again later"), None);
        assert_eq!(delay("something else broke"), None);
    }

    /// An incomplete response says why it stopped. Hitting the output limit
    /// is a truncation; a content filter is not.
    #[tokio::test]
    async fn incomplete_response_reason_decides_the_stop_reason() {
        let incomplete = |reason: &str| {
            sse(serde_json::json!({
                "type": "response.incomplete",
                "response": {"status": "incomplete", "incomplete_details": {"reason": reason}}
            }))
        };
        let (events, _) = parse(
            chunked_response(vec![incomplete("max_output_tokens").into_bytes()]),
            None,
        )
        .await;
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::MaxTokens,
                ..
            })
        ));

        let (events, _) = parse(
            chunked_response(vec![incomplete("content_filter").into_bytes()]),
            None,
        )
        .await;
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop { stop_reason: StopReason::Other(reason), .. })
                if reason == "content_filter"
        ));
    }

    /// A reply that says its turn is not over, or that the backend
    /// interrupted, asks to be sent back; the codex CLI does so.
    #[tokio::test]
    async fn a_reply_that_is_not_over_pauses_the_turn() {
        let ended = |kind: &str, response: Value| {
            sse(serde_json::json!({"type": format!("response.{kind}"), "response": response}))
        };
        let cases = [
            (
                ended(
                    "completed",
                    serde_json::json!({"status": "completed", "end_turn": false}),
                ),
                StopReason::PauseTurn,
            ),
            (
                ended(
                    "incomplete",
                    serde_json::json!({"status": "incomplete", "incomplete_details": {"reason": "interrupted"}}),
                ),
                StopReason::PauseTurn,
            ),
            (
                ended(
                    "completed",
                    serde_json::json!({"status": "completed", "end_turn": true}),
                ),
                StopReason::EndTurn,
            ),
        ];
        for (body, expected) in cases {
            let (events, _) = parse(chunked_response(vec![body.clone().into_bytes()]), None).await;
            let Some(ProviderEvent::MessageStop { stop_reason, .. }) = events.last() else {
                panic!("no stop for {body}");
            };
            assert_eq!(
                format!("{stop_reason:?}"),
                format!("{expected:?}"),
                "{body}"
            );
        }
    }

    fn tool_args(events: &[ProviderEvent]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ToolUseDelta { partial_json, .. } => Some(partial_json.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Regression: arguments were read only from the delta events. A call
    /// whose arguments arrive on the finished item alone ran with empty
    /// input.
    #[tokio::test]
    async fn function_call_arguments_fall_back_to_the_finished_item() {
        // Announced, no argument deltas, arguments on the finished item.
        let body = [
            sse(serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "shell"}
            })),
            sse(serde_json::json!({
                "type": "response.output_item.done",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                         "name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
            })),
            completed("completed"),
        ]
        .concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        assert_eq!(tool_args(&events), "{\"cmd\":\"ls\"}");

        // Never announced: the finished item is all there is.
        let body = [
            sse(serde_json::json!({
                "type": "response.output_item.done",
                "item": {"type": "function_call", "id": "fc_2", "call_id": "call_2",
                         "name": "read_file", "arguments": "{\"path\":\"a\"}"}
            })),
            completed("completed"),
        ]
        .concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        assert!(events.iter().any(
            |e| matches!(e, ProviderEvent::ToolUseStart { id, name } if id == "call_2" && name == "read_file")
        ));
        assert_eq!(tool_args(&events), "{\"path\":\"a\"}");
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                ..
            })
        ));
    }

    /// Arguments that were streamed are not sent a second time from the
    /// finished item.
    #[tokio::test]
    async fn streamed_function_call_arguments_are_not_duplicated() {
        let body = [
            sse(serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "shell"}
            })),
            sse(serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_1", "delta": "{\"cmd\":\"ls\"}"
            })),
            sse(serde_json::json!({
                "type": "response.output_item.done",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                         "name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
            })),
            completed("completed"),
        ]
        .concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        assert_eq!(tool_args(&events), "{\"cmd\":\"ls\"}");
        let starts = events
            .iter()
            .filter(|e| matches!(e, ProviderEvent::ToolUseStart { .. }))
            .count();
        assert_eq!(starts, 1);
    }

    #[tokio::test]
    async fn silent_stream_ends_with_an_idle_timeout_error() {
        let (events, error) = parse(
            stalled_response(vec![text_delta("partial").into_bytes()]),
            Some(Duration::from_millis(50)),
        )
        .await;
        assert_eq!(text_of(&events), "partial");
        let error = error.expect("a stalled stream must time out");
        assert_eq!(
            error.downcast_ref::<ProviderError>().unwrap().kind,
            ProviderErrorKind::IdleTimeout
        );
    }

    #[tokio::test]
    async fn function_call_stream_ends_in_tool_use() {
        let body = [
            sse(serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "shell"}
            })),
            sse(serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_1", "delta": "{\"cmd\":\"ls\"}"
            })),
            sse(serde_json::json!({
                "type": "response.output_item.done",
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1"}
            })),
            completed("completed"),
        ]
        .concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        assert!(events.iter().any(
            |e| matches!(e, ProviderEvent::ToolUseStart { id, name } if id == "call_1" && name == "shell")
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::ToolUseStop { id } if id == "call_1"))
        );
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                ..
            })
        ));
    }

    fn served_with_levels(levels: &[&str], summaries: Option<bool>) -> ServedModel {
        ServedModel {
            slug: "codex-model".to_string(),
            reasoning_levels: levels.iter().map(|l| l.to_string()).collect(),
            reasoning_summaries: summaries,
            ..Default::default()
        }
    }

    /// Every request asks for reasoning at the chosen effort, with a
    /// summary to show, and for the encrypted reasoning the next request of
    /// a tool loop needs, since responses are not stored.
    #[test]
    fn codex_body_carries_reasoning_settings_per_effort() {
        use ReasoningEffort::*;
        let served = served_with_levels(&["none", "low", "medium", "high", "xhigh"], None);
        for (effort, expected) in [
            (Off, "none"),
            (Low, "low"),
            (Medium, "medium"),
            (High, "high"),
            (Xhigh, "xhigh"),
            // No `max` on this model: the nearest level is `xhigh`.
            (Max, "xhigh"),
        ] {
            let mut req = make_request();
            req.reasoning_effort = effort;
            let body = build_codex_body(&req, Some(&served), None);
            assert_eq!(
                body["reasoning"],
                serde_json::json!({"effort": expected, "summary": "auto"}),
                "{effort}"
            );
            assert_eq!(
                body["include"],
                serde_json::json!(["reasoning.encrypted_content"])
            );
            assert_eq!(body["store"], false);
        }
    }

    /// Without the model's served levels only the ones every model accepts
    /// are used, and off becomes the lowest of them.
    #[test]
    fn codex_effort_without_served_levels_stays_within_safe_levels() {
        use ReasoningEffort::*;
        assert_eq!(codex_effort(Off, &[]), "low");
        assert_eq!(codex_effort(Medium, &[]), "medium");
        assert_eq!(codex_effort(Max, &[]), "high");
        let minimal = ["minimal".to_string(), "low".to_string(), "high".to_string()];
        assert_eq!(codex_effort(Off, &minimal), "minimal");
        // Medium is missing: the tie between low and high goes to low.
        assert_eq!(codex_effort(Medium, &minimal), "low");
    }

    #[test]
    fn codex_summary_is_left_out_when_the_model_rejects_it() {
        let served = served_with_levels(&["low", "medium", "high"], Some(false));
        let body = build_codex_body(&make_request(), Some(&served), None);
        assert!(body["reasoning"].get("summary").is_none(), "{body}");
    }

    /// Reasoning items go back in place, before the call they led to, with
    /// their encrypted content. Reasoning from other providers stays out.
    #[test]
    fn codex_body_echoes_reasoning_items_in_order() {
        let mut req = make_request();
        req.messages = vec![
            ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "list files".to_string(),
                }],
            },
            ProviderMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        text: "anthropic".to_string(),
                        signature: Some("sig".to_string()),
                        replay: None,
                    },
                    ContentBlock::Text {
                        text: "Looking.".to_string(),
                    },
                    ContentBlock::Thinking {
                        text: "Plan.\n\nRun ls.".to_string(),
                        signature: None,
                        replay: Some(ReasoningReplay::OpenaiReasoning {
                            id: Some("rs_1".to_string()),
                            summary: vec!["Plan.".to_string(), "Run ls.".to_string()],
                            encrypted_content: Some("gAAAAABenc".to_string()),
                        }),
                    },
                    ContentBlock::ToolUse {
                        id: "call_1".to_string(),
                        name: "shell".to_string(),
                        input: serde_json::json!({"cmd": "ls"}),
                        preview: None,
                    },
                ],
            },
        ];
        let body = build_codex_body(&req, None, None);
        let input = body["input"].as_array().unwrap();
        let kinds: Vec<&str> = input
            .iter()
            .map(|item| match item["type"].as_str().unwrap() {
                "message" => item["role"].as_str().unwrap(),
                kind => kind,
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["user", "assistant", "reasoning", "function_call"]
        );
        assert_eq!(
            input[2],
            serde_json::json!({
                "type": "reasoning",
                "id": "rs_1",
                "summary": [
                    {"type": "summary_text", "text": "Plan."},
                    {"type": "summary_text", "text": "Run ls."}
                ],
                "encrypted_content": "gAAAAABenc"
            })
        );
    }

    /// A reasoning item, shaped as the backend sends it with
    /// `include: ["reasoning.encrypted_content"]`.
    fn reasoning_item() -> Value {
        serde_json::json!({
            "type": "reasoning",
            "id": "rs_68",
            "summary": [
                {"type": "summary_text", "text": "**Listing files**\n\nI will run ls."},
                {"type": "summary_text", "text": "Then read the README."}
            ],
            "encrypted_content": "gAAAAABo_encrypted=="
        })
    }

    fn reasoning_stream() -> String {
        [
            sse(serde_json::json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"type": "reasoning", "id": "rs_68", "summary": []}
            })),
            sse(serde_json::json!({
                "type": "response.reasoning_summary_part.added",
                "item_id": "rs_68", "output_index": 0, "summary_index": 0,
                "part": {"type": "summary_text", "text": ""}
            })),
            sse(serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": "rs_68", "output_index": 0, "summary_index": 0,
                "delta": "**Listing files**\n\n"
            })),
            sse(serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": "rs_68", "output_index": 0, "summary_index": 0,
                "delta": "I will run ls."
            })),
            sse(serde_json::json!({
                "type": "response.reasoning_summary_part.added",
                "item_id": "rs_68", "output_index": 0, "summary_index": 1,
                "part": {"type": "summary_text", "text": ""}
            })),
            sse(serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "item_id": "rs_68", "output_index": 0, "summary_index": 1,
                "delta": "Then read the README."
            })),
            sse(serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": reasoning_item()
            })),
            sse(serde_json::json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {"type": "function_call", "id": "fc_1", "call_id": "call_1",
                         "name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
            })),
            completed("completed"),
        ]
        .concat()
    }

    #[tokio::test]
    async fn indexed_reasoning_summaries_keep_boundaries_without_part_added_events() {
        for (added, indexed) in [(false, true), (true, true), (true, false)] {
            let mut frames = Vec::new();
            for (index, chunks) in [["**First", " summary**"], ["**Second", " summary**"]]
                .iter()
                .enumerate()
            {
                if added {
                    frames.push(sse(serde_json::json!({
                        "type": "response.reasoning_summary_part.added", "item_id": "rs_parts",
                        "summary_index": index, "part": {"type":"summary_text","text":""}
                    })));
                }
                for chunk in chunks {
                    let mut delta = serde_json::json!({
                        "type": "response.reasoning_summary_text.delta", "item_id": "rs_parts",
                        "summary_index": index, "delta": chunk
                    });
                    if !indexed {
                        delta.as_object_mut().unwrap().remove("summary_index");
                    }
                    frames.push(sse(delta));
                }
            }
            frames.push(sse(
                serde_json::json!({"type":"response.output_item.done", "item": {
                    "type":"reasoning", "id":"rs_parts", "summary":[
                        {"type":"summary_text","text":"**First summary**"},
                        {"type":"summary_text","text":"**Second summary**"}
                    ]
                }}),
            ));
            frames.push(completed("completed"));
            let (events, error) =
                parse(chunked_response(vec![frames.concat().into_bytes()]), None).await;
            assert!(error.is_none(), "{error:?}");
            let streamed: String = events
                .iter()
                .filter_map(|event| match event {
                    ProviderEvent::ThinkingDelta { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let finished = events
                .iter()
                .find_map(|event| match event {
                    ProviderEvent::ThinkingDone { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .unwrap();
            assert_eq!(
                streamed, "**First summary**\n\n**Second summary**",
                "part-added={added}"
            );
            assert_eq!(streamed, finished);
        }
    }

    #[tokio::test]
    async fn separate_reasoning_items_do_not_glue_live_summaries_together() {
        let mut frames = Vec::new();
        for (id, text) in [
            ("rs_first", "**First summary**"),
            ("rs_second", "**Second summary**"),
        ] {
            frames.push(sse(serde_json::json!({
                "type":"response.reasoning_summary_text.delta", "item_id":id,
                "summary_index":0, "delta":text
            })));
            frames.push(sse(
                serde_json::json!({"type":"response.output_item.done", "item":{
                    "type":"reasoning", "id":id, "summary":[{"type":"summary_text","text":text}]
                }}),
            ));
        }
        frames.push(completed("completed"));
        let (events, error) =
            parse(chunked_response(vec![frames.concat().into_bytes()]), None).await;
        assert!(error.is_none(), "{error:?}");
        let streamed: String = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ThinkingDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let finished: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ThinkingDone { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed, "**First summary**\n\n**Second summary**");
        assert_eq!(streamed, finished.join("\n\n"));
    }

    /// Summary deltas stream as thinking, and the finished item is handed
    /// over whole so it can be sent back.
    #[tokio::test]
    async fn reasoning_summary_streams_and_item_is_captured() {
        let (events, error) = parse(
            chunked_response(vec![reasoning_stream().into_bytes()]),
            None,
        )
        .await;
        assert!(error.is_none(), "{error:?}");
        let streamed: String = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ThinkingDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let expected_text = "**Listing files**\n\nI will run ls.\n\nThen read the README.";
        assert_eq!(streamed, expected_text);
        let done = events
            .iter()
            .find_map(|e| match e {
                ProviderEvent::ThinkingDone {
                    text,
                    signature,
                    replay,
                } => Some((text.clone(), signature.clone(), replay.clone())),
                _ => None,
            })
            .expect("a finished reasoning item");
        assert_eq!(
            done.0, expected_text,
            "the stored text matches what streamed"
        );
        assert_eq!(done.1, None);
        assert_eq!(
            done.2,
            Some(ReasoningReplay::OpenaiReasoning {
                id: Some("rs_68".to_string()),
                summary: vec![
                    "**Listing files**\n\nI will run ls.".to_string(),
                    "Then read the README.".to_string()
                ],
                encrypted_content: Some("gAAAAABo_encrypted==".to_string()),
            })
        );
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                ..
            })
        ));
    }

    /// The item captured from the stream goes back in the next request
    /// exactly as the backend sent it.
    #[tokio::test]
    async fn captured_reasoning_item_is_echoed_unchanged() {
        let (events, _) = parse(
            chunked_response(vec![reasoning_stream().into_bytes()]),
            None,
        )
        .await;
        let Some(ProviderEvent::ThinkingDone {
            text,
            signature,
            replay,
        }) = events
            .into_iter()
            .find(|e| matches!(e, ProviderEvent::ThinkingDone { .. }))
        else {
            panic!("no reasoning item");
        };
        let mut req = make_request();
        req.messages = vec![ProviderMessage {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                text,
                signature,
                replay,
            }],
        }];
        let body = build_codex_body(&req, None, None);
        assert_eq!(
            serde_json::to_string(&body["input"][0]).unwrap(),
            serde_json::to_string(&reasoning_item()).unwrap()
        );
    }

    #[test]
    fn the_backend_endpoints_follow_the_base_url() {
        let provider = |base: Option<&str>| {
            OpenAiProvider::new(
                "p".into(),
                base,
                None,
                Arc::new(crate::credential::NoCredential),
                BTreeMap::new(),
                &HttpOptions::default(),
            )
        };
        assert_eq!(
            provider(None).responses_url(),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            provider(Some("http://127.0.0.1:9/gw/")).responses_url(),
            "http://127.0.0.1:9/gw/codex/responses"
        );
    }

    /// The request carries what the codex CLI sends for the model the
    /// backend lists: tool choice, parallel calls, verbosity, and typed
    /// message items.
    #[test]
    fn codex_body_follows_the_served_model_like_the_codex_cli() {
        let req = make_request();
        let served = ServedModel {
            slug: "codex-model".to_string(),
            verbosity: Some("low".to_string()),
            ..Default::default()
        };
        let body = build_codex_body(&req, Some(&served), None);
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["text"], json!({"verbosity": "low"}));
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "message");
        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["role"], "assistant");

        // A model the backend has not described still gets parallel calls,
        // and the default verbosity.
        let body = build_codex_body(&req, None, None);
        assert_eq!(body["parallel_tool_calls"], true);
        assert!(body.get("text").is_none());
    }

    /// Regression: a request without tools, such as a compaction, asked for
    /// parallel calls whenever the backend listed the model as taking them.
    /// The codex CLI never pairs parallel calls with an empty tool list.
    #[test]
    fn a_request_without_tools_asks_for_no_parallel_calls() {
        let req = ProviderRequest {
            tools: vec![],
            ..make_request()
        };
        // A cache written before the fix still carries the flag.
        let served: ServedModel =
            serde_json::from_value(json!({"slug": "codex-model", "parallel_tool_calls": true}))
                .unwrap();
        let body = build_codex_body(&req, Some(&served), None);
        assert_eq!(body["tools"], json!([]));
        assert_eq!(body["parallel_tool_calls"], false);
    }

    /// Regression: a failure with a code nobody listed ended the turn. The
    /// codex CLI retries it, and only codes it knows to be final stop.
    #[tokio::test]
    async fn unknown_failure_codes_are_retried() {
        let failed =
            |error: Value| sse(json!({"type": "response.failed", "response": {"error": error}}));
        for error in [
            json!({"code": "some_new_code", "message": "hiccup"}),
            json!({"message": "no code at all"}),
        ] {
            let (_, error) = parse(chunked_response(vec![failed(error).into_bytes()]), None).await;
            let error = error.expect("failure surfaces");
            let typed = error.downcast_ref::<ProviderError>().unwrap();
            assert_eq!(typed.kind, ProviderErrorKind::Server, "{}", typed.message);
        }
        let (_, error) = parse(
            chunked_response(vec![
                failed(json!({"code": "invalid_prompt", "message": "no"})).into_bytes(),
            ]),
            None,
        )
        .await;
        let error = error.expect("failure surfaces");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Fatal);
    }

    fn message_done(id: &str, text: &str) -> String {
        sse(json!({
            "type": "response.output_item.done",
            "item": {"type": "message", "id": id, "role": "assistant",
                     "content": [{"type": "output_text", "text": text}]}
        }))
    }

    /// Regression: text came only from deltas, so a reply the backend sent
    /// whole on the finished item came out empty.
    #[tokio::test]
    async fn message_text_falls_back_to_the_finished_item() {
        let body = [message_done("msg_1", "whole reply"), completed("completed")].concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        assert_eq!(text_of(&events), "whole reply");

        // Streamed text is not repeated.
        let body = [
            sse(json!({"type": "response.output_text.delta", "item_id": "msg_1", "delta": "hi"})),
            message_done("msg_1", "hi"),
            completed("completed"),
        ]
        .concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        assert_eq!(text_of(&events), "hi");
    }
}
