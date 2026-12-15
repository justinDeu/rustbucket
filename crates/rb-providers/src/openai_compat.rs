use crate::credential::{
    Credential, CredentialSource, add_extra_headers, credential_headers, send_with_credential,
};
use crate::error::ProviderError;
use crate::kinds::HttpOptions;
use crate::model_text;
use crate::sse::{PumpEnd, SseEvent, SseReader, pump};
use crate::transport;
use crate::{
    ChannelStream, FormatGate, ImageBytes, JsonSchemaFormat, ModelList, ModelListing, Provider,
    ProviderEvent, ProviderEventStream, ProviderMessage, ProviderRequest, ReasoningEffort,
    ResponseFormatSupport, StopReason, Usage, cache_creation_or_uncached_remainder,
    rejected_response_format,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use rb_schema::transcript::{ContentBlock, ImageRef, Role};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

type EventSender = mpsc::UnboundedSender<Result<ProviderEvent>>;

/// A generic OpenAI-compatible chat-completions provider.
///
/// Accepts a `base_url` so any endpoint that speaks the OpenAI chat
/// completions protocol can be used without new Rust code.
#[derive(Clone, Debug)]
pub struct OpenAiCompatProvider {
    creds: Arc<dyn CredentialSource>,
    /// Without a trailing slash.
    base_url: String,
    default_model: String,
    client: reqwest::Client,
    /// Fetches the model list, a small request the middleware may retry.
    list_client: reqwest_middleware::ClientWithMiddleware,
    http: HttpOptions,
    headers: BTreeMap<String, String>,
    /// Names the endpoint in error messages: the host of `base_url`.
    label: String,
    /// The vendor's request parameters, decided by `base_url`.
    dialect: ChatDialect,
    /// Remembers a `response_format` the endpoint refused with a 400.
    format: FormatGate,
}

/// The request parameters a chat-completions vendor documents. A vendor
/// not listed gets none: its `reasoning_content` is shown but not sent
/// back. Chat Completions sends reasoning_effort only when the user has
/// explicitly mapped the level for this model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatDialect {
    Generic,
    /// OpenAI Platform Chat Completions uses `max_completion_tokens`.
    OpenAi,
    /// z.ai (Zhipu GLM). Documents `thinking: {"type": "enabled" |
    /// "disabled"}`, and requires the complete, unmodified
    /// `reasoning_content` back in assistant messages during tool calls.
    Zai,
}

impl ChatDialect {
    pub fn for_base_url(base_url: &str) -> Self {
        let host = url::Url::parse(base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        let on = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
        if host == "api.openai.com" {
            Self::OpenAi
        } else if on("z.ai") || on("bigmodel.cn") {
            Self::Zai
        } else {
            Self::Generic
        }
    }

    /// The `response_format` this dialect sends for a requested
    /// [`JsonSchemaFormat`]. OpenAI's chat completions (and the vendors that
    /// follow it) take the schema itself; z.ai's dialect only forces JSON
    /// output, with the shape left to the prompt.
    fn response_format(self, format: &JsonSchemaFormat) -> Value {
        match self {
            Self::Generic | Self::OpenAi => json!({
                "type": "json_schema",
                "json_schema": {
                    "name": format.name,
                    "schema": format.schema,
                    "strict": format.strict,
                },
            }),
            Self::Zai => json!({"type": "json_object"}),
        }
    }

    /// What [`Provider::response_format_support`] reports for this dialect.
    fn response_format_support(self) -> ResponseFormatSupport {
        match self {
            Self::Generic | Self::OpenAi => ResponseFormatSupport::Schema,
            Self::Zai => ResponseFormatSupport::JsonOnly,
        }
    }
}

impl OpenAiCompatProvider {
    pub fn new(
        base_url: String,
        default_model: String,
        creds: Arc<dyn CredentialSource>,
        headers: BTreeMap<String, String>,
        http: &HttpOptions,
    ) -> Self {
        tracing::info!(
            base_url = %base_url,
            model = %default_model,
            "initializing OpenAI-compat provider"
        );
        let label = url::Url::parse(&base_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_else(|| "the provider".to_string());
        let dialect = ChatDialect::for_base_url(&base_url);
        Self {
            creds,
            base_url: base_url.trim_end_matches('/').to_string(),
            default_model,
            client: http.streaming_client(),
            list_client: http.retrying_client(),
            http: http.clone(),
            headers,
            label,
            dialect,
            format: FormatGate::default(),
        }
    }

    fn headers(
        &self,
        credential: &Credential,
    ) -> Result<reqwest::header::HeaderMap, ProviderError> {
        let mut headers = credential_headers(credential, None)?;
        add_extra_headers(&mut headers, &self.headers)?;
        Ok(headers)
    }

    /// Send `body` and wait for the response head.
    async fn post(
        &self,
        body: &Value,
        url: &str,
        stream: crate::transport::StreamOptions,
    ) -> Result<reqwest::Response> {
        let response =
            send_with_credential(&self.label, self.creds.as_ref(), stream, |credential| {
                Ok(self
                    .client
                    .post(url)
                    .headers(self.headers(credential)?)
                    .json(body))
            })
            .await?;
        Ok(transport::ensure_success(&self.label, response).await?)
    }
}

/// What a 400 that refuses the structured-output parameter names: OpenAI's
/// wording (`Unknown parameter: 'response_format'`), and the words the
/// OpenAI-compatible endpoints use for the same refusal.
const RESPONSE_FORMAT_NEEDLES: &[&str] = &["response_format", "response format", "json_schema"];

#[async_trait]
impl Provider for OpenAiCompatProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        // An endpoint that has refused `response_format` never sees it again,
        // so its requests keep the reply-shape contract in prompt text.
        let format = (!self.format.rejected())
            .then(|| request.response_format.clone())
            .flatten();
        let mut body = build_chat_completions_body(
            &request,
            &self.default_model,
            self.dialect,
            format.as_ref(),
        );
        let url = format!("{}/chat/completions", self.base_url);

        tracing::info!(model = %request.model, url = %url, "sending request to OpenAI-compat endpoint");

        let stream = self.http.stream.for_request(&request.transport);
        let response = match self.post(&body, &url, stream).await {
            Ok(response) => response,
            Err(error) => {
                let Some(provider_error) = error.downcast_ref::<ProviderError>() else {
                    return Err(error);
                };
                if format.is_none()
                    || !rejected_response_format(provider_error, RESPONSE_FORMAT_NEEDLES)
                {
                    return Err(error);
                }
                if self.format.mark_rejected() {
                    tracing::info!(
                        provider = %self.label,
                        "the endpoint refused the structured-output parameter; \
                         sending the rest of this daemon's requests without it"
                    );
                }
                body =
                    build_chat_completions_body(&request, &self.default_model, self.dialect, None);
                self.post(&body, &url, stream).await?
            }
        };

        let (tx, rx) = mpsc::unbounded_channel::<Result<ProviderEvent>>();
        let idle_timeout = stream.idle_timeout;
        let label = self.label.clone();

        tokio::spawn(async move {
            if let Err(err) = parse_chat_completions_sse(response, &tx, &label, idle_timeout).await
            {
                let _ = tx.send(Err(err));
            }
        });

        Ok(Box::pin(ChannelStream::new(rx)))
    }

    fn response_format_support(&self, _model: &str) -> ResponseFormatSupport {
        if self.format.rejected() {
            ResponseFormatSupport::None
        } else {
            self.dialect.response_format_support()
        }
    }

    /// `GET {base_url}/models`. A 401 or 403 means the endpoint rejects the
    /// key, which is told apart from an endpoint that is merely unreachable.
    async fn list_models(&self) -> ModelListing {
        let url = format!("{}/models", self.base_url);
        tracing::info!(url = %url, "fetching model list from provider");
        let mut credential = match self.creds.credential().await {
            Ok(credential) => credential,
            Err(error) => {
                tracing::warn!(error = %error, "no credential for the model list");
                return ModelListing::Unavailable;
            }
        };
        // The retrying client covers a transient blip (429, 5xx, network)
        // that would otherwise yield an empty list. 401 and 403 are not
        // retried by it, so a rejection returns promptly. A 401 asks the
        // source for a new credential once, as a request does: a key that
        // rotated is not a rejected key.
        let mut refreshed = false;
        let response = loop {
            let headers = match self.headers(&credential) {
                Ok(headers) => headers,
                Err(error) => {
                    tracing::warn!(error = %error, "cannot build the model list request");
                    return ModelListing::Unavailable;
                }
            };
            let response = match self.list_client.get(&url).headers(headers).send().await {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!(error = %error, url = %url, "model fetch failed (network)");
                    return ModelListing::Unavailable;
                }
            };
            if response.status() != reqwest::StatusCode::UNAUTHORIZED || refreshed {
                break response;
            }
            refreshed = true;
            match self.creds.refresh(&credential).await {
                Ok(true) => match self.creds.credential().await {
                    Ok(new) => credential = new,
                    Err(error) => {
                        tracing::warn!(error = %error, "no credential for the model list");
                        return ModelListing::Unavailable;
                    }
                },
                Ok(false) => break response,
                Err(error) => {
                    tracing::warn!(error = %error, "could not refresh the credential");
                    break response;
                }
            }
        };
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            tracing::warn!(status = %status, url = %url, "model fetch rejected the key");
            return ModelListing::AuthRejected;
        }
        if !status.is_success() {
            tracing::warn!(status = %status, url = %url, "model fetch returned non-2xx status");
            return ModelListing::Unavailable;
        }
        let body: Value = match response.json().await {
            Ok(body) => body,
            Err(error) => {
                tracing::warn!(error = %error, "model fetch response was not valid JSON");
                return ModelListing::Unavailable;
            }
        };
        let slugs: Vec<String> = body
            .get("data")
            .and_then(Value::as_array)
            .map(|models| {
                models
                    .iter()
                    .filter_map(|model| model.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        tracing::info!(count = slugs.len(), url = %url, "fetched models from provider");
        ModelListing::Listed(ModelList {
            slugs,
            ..ModelList::default()
        })
    }
}

/// Join the request's system blocks into a single chat-completions system
/// message, or `None` when there is no system text.
fn build_chat_system_message(req: &ProviderRequest) -> Option<Value> {
    let mut system_text = String::new();
    for block in &req.system {
        if !system_text.is_empty() {
            system_text.push_str("\n\n");
        }
        system_text.push_str(&block.text);
    }
    if system_text.is_empty() {
        None
    } else {
        Some(json!({"role": "system", "content": system_text}))
    }
}

/// Transform one `Role::User` transcript message into a chat-completions user
/// message (text, file mentions, and skill prompts joined by newlines).
fn transform_chat_user_message(msg: &ProviderMessage, images: &ImageBytes) -> Value {
    let mut text = String::new();
    // Image parts, with the text before each of them. Once a message has
    // an image its content is an array of parts, else a plain string.
    let mut parts: Vec<Value> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text: t } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
            ContentBlock::FileMention { .. } => {
                if let Some(rendered) = model_text::file_mention(block) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&rendered);
                }
            }
            ContentBlock::MonitorNotice { .. } => {
                if let Some(rendered) = model_text::monitor_notice(block) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&rendered);
                }
            }
            ContentBlock::JobNotice { .. } => {
                if let Some(rendered) = model_text::job_notice(block) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&rendered);
                }
            }
            ContentBlock::AgentNotice { .. } => {
                if let Some(rendered) = model_text::agent_notice(block) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&rendered);
                }
            }
            ContentBlock::ResourceMention { .. } => {
                if let Some(rendered) = model_text::resource_mention(block) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&rendered);
                }
            }
            ContentBlock::SkillInvocation { prompt, .. } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(prompt);
            }
            ContentBlock::Image(image) => {
                parts.push(json!({"type": "text", "text": model_text::image_label(image)}));
                parts.push(chat_image_part(image, images));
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
    if parts.is_empty() {
        return json!({"role": "user", "content": text});
    }
    // The images come first, as they do on the Anthropic wire: the text is
    // what the user asks about them.
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    json!({"role": "user", "content": parts})
}

/// The `image_url` part for `image`, or a text part saying why not.
fn chat_image_part(image: &ImageRef, images: &ImageBytes) -> Value {
    match images.get(&image.hash) {
        Some(bytes) => json!({
            "type": "image_url",
            "image_url": {"url": model_text::image_data_url(image, bytes)},
        }),
        None => json!({"type": "text", "text": model_text::image_unavailable(image)}),
    }
}

/// The note message at `index` as a `user` message with its reminders, one
/// after another. Chat Completions has no other role a mid-conversation
/// note can take: `system` is the operator prompt at the top.
fn transform_chat_note(
    messages: &[ProviderMessage],
    index: usize,
    names: &std::collections::HashMap<&str, &str>,
) -> Option<Value> {
    if model_text::note_is_spent(messages, index) {
        return None;
    }
    let texts = model_text::note_texts(&messages[index], names);
    (!texts.is_empty()).then(|| json!({"role": "user", "content": texts.join("\n")}))
}

/// Transform one `Role::Assistant` transcript message into a chat-completions
/// assistant message, attaching `tool_calls` when tool uses are present.
///
/// Reasoning never joins the visible `content`. A vendor that wants it back
/// gets it in `reasoning_content`, exactly as it streamed.
fn transform_chat_assistant_message(msg: &ProviderMessage, dialect: ChatDialect) -> Value {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();

    for block in &msg.content {
        match block {
            // Only reasoning that arrived as `reasoning_content` qualifies.
            // Signed or encrypted reasoning belongs to another API.
            ContentBlock::Thinking {
                text: t,
                signature: None,
                replay: None,
            } => reasoning.push_str(t),
            ContentBlock::Thinking { .. } => {}
            ContentBlock::Text { text: t } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": input.to_string(),
                    }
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

    let mut entry = json!({"role": "assistant", "content": text});
    if dialect == ChatDialect::Zai && !reasoning.is_empty() {
        entry["reasoning_content"] = Value::String(reasoning);
    }
    if !tool_calls.is_empty() {
        entry["tool_calls"] = Value::Array(tool_calls);
    }
    entry
}

/// z.ai's `thinking` parameter for `effort`. z.ai has no effort levels, so
/// any level but off turns thinking on. GLM-5.3 models always think and
/// cannot be told not to, so off sends nothing to them.
fn zai_thinking(model: &str, effort: ReasoningEffort) -> Option<Value> {
    if effort != ReasoningEffort::Off {
        return Some(json!({"type": "enabled"}));
    }
    let always_thinks = model.to_ascii_lowercase().starts_with("glm-5.3");
    (!always_thinks).then(|| json!({"type": "disabled"}))
}

/// Append the chat-completions `tool`-role messages for one `Role::Tool`
/// transcript message.
///
/// A `tool` message holds text only. The images of a result go to `pending`,
/// and the caller sends them as one `user` message behind the run of tool
/// messages: a message of another role in between would break the pairing of
/// every call with its result.
fn append_chat_tool_messages(
    messages: &mut Vec<Value>,
    msg: &ProviderMessage,
    images: &ImageBytes,
    pending: &mut Vec<Value>,
) {
    for block in &msg.content {
        match block {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                cleared_at,
                images: result_images,
                ..
            } => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_use_id,
                    "content": model_text::tool_output(output, *cleared_at),
                }));
                if cleared_at.is_none() {
                    for image in result_images {
                        pending.push(json!({
                            "type": "text",
                            "text": format!(
                                "Image from the result of tool call {tool_use_id}: {}",
                                model_text::image_label(image)
                            ),
                        }));
                        pending.push(chat_image_part(image, images));
                    }
                }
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

/// Send the images of the tool results just appended as a `user` message.
fn flush_tool_images(messages: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if !pending.is_empty() {
        messages.push(json!({"role": "user", "content": std::mem::take(pending)}));
    }
}

/// Build the chat-completions `tools` array from the request's descriptors.
fn build_chat_tools(req: &ProviderRequest) -> Vec<Value> {
    let mut tool_specs: Vec<Value> = Vec::new();
    for tool in &req.tools {
        tool_specs.push(json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema,
            }
        }));
    }
    tool_specs
}

pub fn build_chat_completions_body(
    req: &ProviderRequest,
    default_model: &str,
    dialect: ChatDialect,
    format: Option<&JsonSchemaFormat>,
) -> Value {
    let model = if req.model.is_empty() {
        default_model.to_string()
    } else {
        req.model.clone()
    };

    let mut messages: Vec<Value> = Vec::new();

    if let Some(system_msg) = build_chat_system_message(req) {
        messages.push(system_msg);
    }

    let names = model_text::tool_names(&req.messages);
    let mut tool_images: Vec<Value> = Vec::new();
    for (index, msg) in req.messages.iter().enumerate() {
        if !matches!(msg.role, Role::Tool | Role::System) {
            flush_tool_images(&mut messages, &mut tool_images);
        }
        match msg.role {
            Role::User => messages.push(transform_chat_user_message(msg, &req.images)),
            Role::Assistant => messages.push(transform_chat_assistant_message(msg, dialect)),
            Role::Tool => {
                append_chat_tool_messages(&mut messages, msg, &req.images, &mut tool_images);
            }
            Role::System => {}
            Role::Note => messages.extend(transform_chat_note(&req.messages, index, &names)),
        }
    }
    flush_tool_images(&mut messages, &mut tool_images);

    let tool_specs = build_chat_tools(req);

    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        // A chat-completions stream carries token usage only when asked.
        // Without it the context meter has nothing to show.
        "stream_options": {"include_usage": true},
    });

    if let Some(temp) = req.temperature {
        body["temperature"] = Value::from(temp);
    }
    if let Some(max_tokens) = req.max_tokens {
        let field = match dialect {
            ChatDialect::OpenAi => "max_completion_tokens",
            ChatDialect::Generic | ChatDialect::Zai => "max_tokens",
        };
        body[field] = Value::from(max_tokens);
    }
    if !tool_specs.is_empty() {
        body["tools"] = Value::Array(tool_specs);
        body["tool_choice"] = Value::String("auto".to_string());
    }
    if matches!(dialect, ChatDialect::Generic | ChatDialect::OpenAi)
        && let Some(name) = &req.effort_name
    {
        body["reasoning_effort"] = Value::String(name.clone());
    }
    if dialect == ChatDialect::Zai
        && let Some(thinking) = zai_thinking(&model, req.reasoning_effort)
    {
        body["thinking"] = thinking;
    }
    if let Some(format) = format {
        body["response_format"] = dialect.response_format(format);
    }

    body
}

/// Parser state for one streamed response.
#[derive(Default)]
struct ChatStream {
    /// Tool-call index to id, for the calls seen so far.
    tool_calls: BTreeMap<u64, String>,
    finish_reason: Option<String>,
    usage: Option<Usage>,
    /// The `[DONE]` sentinel arrived.
    done: bool,
}

pub async fn parse_chat_completions_sse(
    response: reqwest::Response,
    tx: &EventSender,
    provider: &str,
    idle_timeout: Option<Duration>,
) -> Result<()> {
    let _ = tx.send(Ok(ProviderEvent::MessageStart));

    let mut reader = SseReader::new(Box::pin(response.bytes_stream()), provider, idle_timeout);
    let mut state = ChatStream::default();
    let end = pump(&mut reader, tx, |event| state.handle(&event, tx, provider)).await?;
    if end == PumpEnd::ConsumerGone {
        return Ok(());
    }

    // A finished response has a finish reason, the `[DONE]` sentinel, or
    // both. A body that ends with neither was cut off, and must not pass
    // for a finished reply.
    if !state.done && state.finish_reason.is_none() {
        return Err(ProviderError::incomplete_stream(provider).into());
    }

    // BTreeMap iterates in ascending key order, so parallel tool calls emit
    // their ToolUseStop events deterministically by tool-call index.
    for (_index, id) in state.tool_calls {
        let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
    }

    let stop_reason = match state.finish_reason.as_deref() {
        Some("tool_calls") => StopReason::ToolUse,
        Some("length") => StopReason::MaxTokens,
        Some("stop") | None => StopReason::EndTurn,
        Some(other) => StopReason::Other(other.to_string()),
    };
    let _ = tx.send(Ok(ProviderEvent::MessageStop {
        stop_reason,
        usage: state.usage,
    }));

    Ok(())
}

impl ChatStream {
    /// Apply one server-sent event. Returns `true` on the `[DONE]` sentinel.
    /// The finish reason does not end the stream: the usage chunk follows it.
    fn handle(&mut self, event: &SseEvent, tx: &EventSender, provider: &str) -> Result<bool> {
        let (documents, done) = event.chat_documents(provider)?;
        for value in documents {
            // Servers report a failure that happens after the `200` as an
            // error object in the stream.
            if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
                return Err(stream_error(error, provider).into());
            }

            if let Some(usage_v) = value.get("usage").filter(|v| !v.is_null()) {
                self.usage = Some(parse_chat_usage(usage_v));
            }

            let choice = match value
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
            {
                Some(c) => c,
                None => continue,
            };

            if let Some(reason) = choice.get("finish_reason").and_then(|v| v.as_str()) {
                self.finish_reason = Some(reason.to_string());
            }

            let delta = match choice.get("delta") {
                Some(d) => d,
                None => continue,
            };

            emit_chat_text_delta(delta, tx);
            emit_chat_thinking_delta(delta, tx);
            emit_chat_tool_call_deltas(delta, tx, &mut self.tool_calls);
        }

        self.done = done;
        Ok(self.done)
    }
}

/// Classify an error object sent inside the stream.
fn stream_error(error: &Value, provider: &str) -> ProviderError {
    let text = |name: &str| error.get(name).and_then(Value::as_str);
    // `code` is a string on most servers and a number on some.
    let code = text("type").or_else(|| text("code"));
    let message = text("message")
        .map(str::to_string)
        .or_else(|| error.as_str().map(str::to_string))
        .unwrap_or_else(|| error.to_string());
    ProviderError::from_stream_error(code, format!("{provider} reported an error: {message}"))
}

/// Emit a `TextDelta` for the streamed `content` fragment, if non-empty.
fn emit_chat_text_delta(delta: &Value, tx: &EventSender) {
    if let Some(content) = delta.get("content").and_then(|v| v.as_str())
        && !content.is_empty()
    {
        let _ = tx.send(Ok(ProviderEvent::TextDelta {
            text: content.to_string(),
        }));
    }
}

/// Emit a `ThinkingDelta` for the streamed `reasoning_content` fragment, if
/// non-empty.
fn emit_chat_thinking_delta(delta: &Value, tx: &EventSender) {
    if let Some(reasoning) = delta.get("reasoning_content").and_then(|v| v.as_str())
        && !reasoning.is_empty()
    {
        let _ = tx.send(Ok(ProviderEvent::ThinkingDelta {
            text: reasoning.to_string(),
        }));
    }
}

/// Update `tool_call_state` and emit `ToolUseStart`/`ToolUseDelta` for each
/// streamed tool-call fragment in this delta.
fn emit_chat_tool_call_deltas(
    delta: &Value,
    tx: &EventSender,
    tool_call_state: &mut BTreeMap<u64, String>,
) {
    if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for call in tool_calls {
            let index = call.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
            let new_id = call.get("id").and_then(|v| v.as_str());
            let name = call
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str());
            let args = call
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(|v| v.as_str());

            if let Some(id) = new_id
                && let std::collections::btree_map::Entry::Vacant(e) = tool_call_state.entry(index)
            {
                e.insert(id.to_string());
                let _ = tx.send(Ok(ProviderEvent::ToolUseStart {
                    id: id.to_string(),
                    name: name.unwrap_or("").to_string(),
                }));
            }

            if let Some(args_frag) = args
                && !args_frag.is_empty()
                && let Some(id) = tool_call_state.get(&index).cloned()
            {
                let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                    id,
                    partial_json: args_frag.to_string(),
                }));
            }
        }
    }
}

fn parse_chat_usage(usage: &Value) -> Usage {
    let input_tokens = usage
        .get("prompt_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let output_tokens = usage
        .get("completion_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let prompt_details = usage.get("prompt_tokens_details");
    let cache_read_tokens = prompt_details
        .and_then(|v| v.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .map(|n| n as u32);
    let (cache_creation_tokens, cache_creation_estimated) = cache_creation_or_uncached_remainder(
        prompt_details
            .and_then(|v| v.get("cache_creation_tokens"))
            .or_else(|| prompt_details.and_then(|v| v.get("cache_write_tokens")))
            .and_then(|v| v.as_u64())
            .map(|n| n as u32),
        prompt_details
            .and_then(|v| v.get("uncached_tokens"))
            .and_then(|v| v.as_u64())
            .map(|n| n as u32),
        cache_read_tokens,
        input_tokens,
    );
    let reasoning_tokens = usage
        .get("completion_tokens_details")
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

/// Validate that a model name is acceptable (non-empty is sufficient for
/// openai-compat; the server will reject unknown models with a clear error).
pub fn validate_model_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(anyhow!("model name must not be empty"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProviderMessage, ProviderRequest, ReasoningEffort, ReasoningReplay, SystemBlock};
    use rb_schema::tool::{Concurrency, ToolCategory, ToolDescriptor};
    use rb_schema::transcript::{ContentBlock, Role};

    fn make_request(model: &str) -> ProviderRequest {
        ProviderRequest {
            model: model.to_string(),
            system: vec![SystemBlock {
                text: "System prompt here.".to_string(),
                cache: false,
            }],
            messages: vec![
                ProviderMessage {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "Hello".to_string(),
                    }],
                },
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "Hi there".to_string(),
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
            max_tokens: Some(512),
            temperature: Some(0.5),
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        }
    }

    #[test]
    fn body_maps_the_basic_request() {
        let req = make_request("gpt-4");
        let body = build_chat_completions_body(&req, "default-model", ChatDialect::Generic, None);
        assert_eq!(body["model"], "gpt-4");

        let messages = body["messages"].as_array().unwrap();
        // [system, user, assistant]
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "System prompt here.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "Hello");
        assert_eq!(messages[2]["role"], "assistant");

        assert!((body["temperature"].as_f64().unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(body["max_tokens"].as_u64().unwrap(), 512);

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["function"]["name"], "read_file");
        assert_eq!(body["tool_choice"], "auto");
    }

    #[test]
    fn chat_presets_use_their_endpoint_token_limit_and_keep_model_ids_intact() {
        for (url, id, field, absent) in [
            (
                "https://api.openai.com/v1",
                "gpt-5.4-mini",
                "max_completion_tokens",
                "max_tokens",
            ),
            (
                "https://api.synthetic.new/openai/v1",
                "hf:zai-org/GLM-4.7-Flash",
                "max_tokens",
                "max_completion_tokens",
            ),
        ] {
            let dialect = ChatDialect::for_base_url(url);
            let body = build_chat_completions_body(&make_request(id), "fallback", dialect, None);
            assert_eq!(body["model"], id);
            assert_eq!(body[field], 512);
            assert!(body.get(absent).is_none());
            assert_eq!(body["tools"][0]["function"]["name"], "read_file");
        }
    }

    #[test]
    fn body_falls_back_to_default_model_when_empty() {
        let req = make_request("");
        let body = build_chat_completions_body(&req, "default-model", ChatDialect::Generic, None);
        assert_eq!(body["model"], "default-model");
    }

    /// With no resolved limit (an unknown model) the field is left out so
    /// the server applies its own default, rather than a guess that may
    /// exceed what the model allows.
    #[test]
    fn body_omits_max_tokens_when_no_limit_is_resolved() {
        let mut req = make_request("m");
        req.max_tokens = None;
        let body = build_chat_completions_body(&req, "m", ChatDialect::Generic, None);
        assert!(body.get("max_tokens").is_none());
    }

    /// A chat-completions stream reports token usage only on request.
    /// Without it there is no usage event and the context meter stays empty.
    #[test]
    fn body_asks_for_usage_in_the_stream() {
        let req = make_request("m");
        let body = build_chat_completions_body(&req, "m", ChatDialect::Generic, None);
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn body_tool_result_becomes_tool_role_message() {
        let req = ProviderRequest {
            model: "m".to_string(),
            messages: vec![
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "cid-1".to_string(),
                        name: "shell".to_string(),
                        input: serde_json::json!({"cmd": "ls"}),
                        preview: None,
                    }],
                },
                ProviderMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "cid-1".to_string(),
                        output: "output.txt".to_string(),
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
        let body = build_chat_completions_body(&req, "m", ChatDialect::Generic, None);
        let messages = body["messages"].as_array().unwrap();
        let tool_msg = messages.iter().find(|m| m["role"] == "tool");
        assert!(tool_msg.is_some(), "expected a tool-role message");
        assert_eq!(tool_msg.unwrap()["tool_call_id"], "cid-1");
    }

    #[test]
    fn parse_chat_usage_reads_cache_fields() {
        let usage = serde_json::json!({
            "prompt_tokens": 120,
            "completion_tokens": 30,
            "prompt_tokens_details": {
                "cached_tokens": 80,
                "cache_creation_tokens": 40
            },
            "completion_tokens_details": {
                "reasoning_tokens": 7
            }
        });

        let parsed = parse_chat_usage(&usage);
        assert_eq!(parsed.input_tokens, 120);
        assert_eq!(parsed.output_tokens, 30);
        assert_eq!(parsed.cache_read_tokens, Some(80));
        assert_eq!(parsed.cache_creation_tokens, Some(40));
        assert_eq!(parsed.reasoning_tokens, Some(7));
    }

    #[test]
    fn parse_chat_usage_estimates_cache_write_from_uncached_remainder() {
        // z.ai returns cached_tokens but no explicit cache_creation_tokens.
        // The fallback should compute: input_tokens - cached_tokens.
        let usage = serde_json::json!({
            "prompt_tokens": 2163,
            "prompt_tokens_details": {
                "cached_tokens": 1536
            },
            "completion_tokens": 112,
            "completion_tokens_details": {
                "reasoning_tokens": 0
            },
            "total_tokens": 2275
        });

        let parsed = parse_chat_usage(&usage);
        assert_eq!(parsed.input_tokens, 2163);
        assert_eq!(parsed.output_tokens, 112);
        assert_eq!(parsed.cache_read_tokens, Some(1536));
        assert_eq!(parsed.cache_creation_tokens, Some(627)); // 2163 - 1536
        assert_eq!(parsed.reasoning_tokens, Some(0));
    }

    /// Regression: the estimated cache-write count was priced at the
    /// cache-write rate, so a provider that lists none billed every uncached
    /// prompt token as free.
    #[test]
    fn an_estimated_cache_write_bills_as_plain_input() {
        use crate::models::types::ModelPricing;
        let usage = serde_json::json!({
            "prompt_tokens": 10_000,
            "completion_tokens": 1_000,
            "prompt_tokens_details": { "cached_tokens": 2_000 }
        });
        let parsed = parse_chat_usage(&usage);
        assert_eq!(parsed.cache_creation_tokens, Some(8_000));
        assert!(parsed.cache_creation_estimated);

        // glm-4.7 on pay-as-you-go z.ai, as models.dev lists it.
        let zai = ModelPricing::PerToken {
            input: 0.6,
            output: 2.2,
            cache_read: Some(0.11),
            cache_write: Some(0.0),
        };
        let expected = (8_000.0 * 0.6 + 2_000.0 * 0.11 + 1_000.0 * 2.2) / 1e6;
        assert!((zai.cost(&parsed).unwrap() - expected).abs() < 1e-12);

        // OpenRouter Claude lists a write price, but this response reported
        // no write, so nothing bills at it.
        let claude = ModelPricing::PerToken {
            input: 3.0,
            output: 15.0,
            cache_read: Some(0.3),
            cache_write: Some(3.75),
        };
        let expected = (8_000.0 * 3.0 + 2_000.0 * 0.3 + 1_000.0 * 15.0) / 1e6;
        assert!((claude.cost(&parsed).unwrap() - expected).abs() < 1e-12);
    }

    #[test]
    fn a_reported_cache_write_is_not_an_estimate() {
        use crate::models::types::ModelPricing;
        let usage = serde_json::json!({
            "prompt_tokens": 10_000,
            "completion_tokens": 0,
            "prompt_tokens_details": { "cached_tokens": 2_000, "cache_write_tokens": 3_000 }
        });
        let parsed = parse_chat_usage(&usage);
        assert!(!parsed.cache_creation_estimated);
        let claude = ModelPricing::PerToken {
            input: 3.0,
            output: 15.0,
            cache_read: Some(0.3),
            cache_write: Some(3.75),
        };
        let expected = (5_000.0 * 3.0 + 2_000.0 * 0.3 + 3_000.0 * 3.75) / 1e6;
        assert!((claude.cost(&parsed).unwrap() - expected).abs() < 1e-12);
    }

    /// Build a single `data:` SSE event terminated by a blank line.
    fn sse_event(json: &serde_json::Value) -> String {
        format!("data: {}\n\n", json)
    }

    #[tokio::test]
    async fn tool_use_stop_emitted_in_index_order() {
        // Stream parallel tool calls whose deltas arrive out of index order
        // (2, then 0, then 1). The ids encode the index so we can assert on
        // ordering. ToolUseStop must be emitted in ascending tool-call index
        // order, regardless of arrival order.
        let body = [
            sse_event(&serde_json::json!({
                "choices": [{"delta": {"tool_calls": [
                    {"index": 2, "id": "call-2", "type": "function",
                     "function": {"name": "fn", "arguments": "{}"}}
                ]}}]
            })),
            sse_event(&serde_json::json!({
                "choices": [{"delta": {"tool_calls": [
                    {"index": 0, "id": "call-0", "type": "function",
                     "function": {"name": "fn", "arguments": "{}"}}
                ]}}]
            })),
            sse_event(&serde_json::json!({
                "choices": [{"delta": {"tool_calls": [
                    {"index": 1, "id": "call-1", "type": "function",
                     "function": {"name": "fn", "arguments": "{}"}}
                ]}}]
            })),
            sse_event(&serde_json::json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
            })),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();

        let response: reqwest::Response =
            http::Response::new(reqwest::Body::from(body.into_bytes())).into();
        let (tx, mut rx) = mpsc::unbounded_channel();

        parse_chat_completions_sse(response, &tx, "test", None)
            .await
            .expect("stream parse failed");

        let stop_ids: Vec<String> = std::iter::from_fn(|| {
            loop {
                match rx.try_recv() {
                    Ok(Ok(ProviderEvent::ToolUseStop { id })) => return Some(id),
                    Ok(_) => continue,
                    Err(_) => return None,
                }
            }
        })
        .collect();

        assert_eq!(stop_ids, vec!["call-0", "call-1", "call-2"]);
    }

    use crate::error::ProviderErrorKind;
    use crate::sse::test_support::{
        broken_response, chunked_response, every_two_way_split, stalled_response,
    };

    fn text_chunk(text: &str) -> String {
        sse_event(&serde_json::json!({
            "id": "c1", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}],
            "usage": null
        }))
    }

    /// A complete chat-completions stream: text, finish reason, the usage
    /// chunk `include_usage` adds, then `[DONE]`.
    fn text_reply_stream(text: &str) -> String {
        [
            text_chunk(text),
            sse_event(&serde_json::json!({
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                "usage": null
            })),
            sse_event(&serde_json::json!({
                "choices": [],
                "usage": {
                    "prompt_tokens": 2163,
                    "completion_tokens": 112,
                    "prompt_tokens_details": {"cached_tokens": 1536}
                }
            })),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat()
    }

    async fn parse(
        response: reqwest::Response,
        idle_timeout: Option<Duration>,
    ) -> (Vec<ProviderEvent>, Option<anyhow::Error>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = parse_chat_completions_sse(response, &tx, "api.test", idle_timeout).await;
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
        let body = text_reply_stream(text);
        for chunks in every_two_way_split(body.as_bytes()) {
            let (events, error) = parse(chunked_response(chunks), None).await;
            assert!(error.is_none(), "unexpected error: {error:?}");
            assert_eq!(text_of(&events), text);
        }
    }

    /// Chat-completions `prompt_tokens` already includes cached tokens, so
    /// the prompt size is that figure alone.
    #[tokio::test]
    async fn usage_chunk_after_the_finish_reason_is_read() {
        let body = text_reply_stream("hi");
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
        assert_eq!(usage.context_tokens(), 2163 + 112);
    }

    #[tokio::test]
    async fn stream_with_crlf_line_endings_is_parsed() {
        let body = text_reply_stream("hello").replace('\n', "\r\n");
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none(), "unexpected error: {error:?}");
        assert_eq!(text_of(&events), "hello");
    }

    #[tokio::test]
    async fn broken_tool_arguments_do_not_emit_a_tool_stop() {
        let start = serde_json::json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0, "id": "read", "type": "function",
            "function": {"name": "read_file", "arguments": "{"}
        }]}}]});
        let body = format!("data: {start}\n\ndata: {{broken\n\ndata: [DONE]\n\n");
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_some());
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::ToolUseStart { .. }))
        );
        assert!(!events.iter().any(|e| matches!(
            e,
            ProviderEvent::ToolUseStop { .. } | ProviderEvent::MessageStop { .. }
        )));
    }

    /// Some servers put several `data:` lines in one event, with no blank
    /// line between them. Each line is still its own JSON document.
    #[tokio::test]
    async fn back_to_back_data_lines_are_each_parsed() {
        let one = serde_json::json!({"choices": [{"delta": {"content": "a"}}]});
        let two =
            serde_json::json!({"choices": [{"delta": {"content": "b"}, "finish_reason": "stop"}]});
        let body = format!("data: {one}\ndata: {two}\ndata: [DONE]\n\n");
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none(), "unexpected error: {error:?}");
        assert_eq!(text_of(&events), "ab");
    }

    /// Regression: a body that ended early used to be reported as a finished
    /// reply, hiding a dropped connection behind a short answer.
    #[tokio::test]
    async fn stream_that_ends_without_finish_reason_or_done_is_an_error() {
        let body = text_chunk("partial");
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
            "the stream from api.test ended before the response was complete"
        );
    }

    /// A server that never sends `[DONE]` is still complete once it has
    /// given a finish reason.
    #[tokio::test]
    async fn finish_reason_without_done_sentinel_is_complete() {
        let body = text_reply_stream("ok").replace("data: [DONE]\n\n", "");
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none(), "unexpected error: {error:?}");
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop { .. })
        ));
    }

    #[tokio::test]
    async fn connection_reset_mid_stream_is_a_connection_error() {
        let (events, error) = parse(
            broken_response(vec![text_chunk("partial").into_bytes()]),
            None,
        )
        .await;
        assert_eq!(text_of(&events), "partial");
        let error = error.expect("a reset is an error");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Connection);
        assert!(typed.message.starts_with("connection to api.test failed"));
    }

    /// Regression: an error object sent inside the stream used to be
    /// skipped, and the turn ended as an empty, apparently successful reply.
    #[tokio::test]
    async fn error_object_in_the_stream_is_reported() {
        let body = sse_event(&serde_json::json!({
            "error": {"type": "rate_limit_error", "message": "too many requests"}
        }));
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(!events.iter().any(ProviderEvent::is_content));
        let error = error.expect("in-stream error surfaces");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::RateLimited);
        assert_eq!(
            typed.message,
            "api.test reported an error: too many requests"
        );
    }

    #[tokio::test]
    async fn silent_stream_ends_with_an_idle_timeout_error() {
        let (events, error) = parse(
            stalled_response(vec![text_chunk("partial").into_bytes()]),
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

    /// Requests against a real socket: the status line and headers decide
    /// how a failure is classified, and `retry-after` is carried along.
    #[tokio::test]
    async fn http_error_status_is_classified_with_retry_after() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#;
            let response = format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\n\
                 Retry-After: 7\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(response.as_bytes()).await;
        });

        let provider = OpenAiCompatProvider::new(
            format!("http://{addr}"),
            "m".to_string(),
            Arc::new(crate::credential::StaticKey::new("key")),
            BTreeMap::new(),
            &HttpOptions::default(),
        );
        let error = match provider.send(make_request("m")).await {
            Ok(_) => panic!("a 429 must fail the request"),
            Err(error) => error,
        };
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::RateLimited);
        assert_eq!(typed.retry_after, Some(Duration::from_secs(7)));
        assert_eq!(
            typed.message,
            "127.0.0.1 rate limit reached (HTTP 429): slow down"
        );
    }

    #[test]
    fn dialect_follows_the_base_url_host() {
        assert_eq!(
            ChatDialect::for_base_url("https://api.z.ai/api/paas/v4"),
            ChatDialect::Zai
        );
        assert_eq!(
            ChatDialect::for_base_url("https://api.z.ai/api/coding/paas/v4"),
            ChatDialect::Zai
        );
        assert_eq!(
            ChatDialect::for_base_url("https://open.bigmodel.cn/api/paas/v4"),
            ChatDialect::Zai
        );
        assert_eq!(
            ChatDialect::for_base_url("https://notz.ai.example.com/v1"),
            ChatDialect::Generic
        );
        assert_eq!(
            ChatDialect::for_base_url("https://api.deepseek.com/v1"),
            ChatDialect::Generic
        );
    }

    #[test]
    fn chat_effort_names_are_opt_in_and_leave_zai_thinking_alone() {
        let mut req = make_request("glm-4.7");
        req.reasoning_effort = ReasoningEffort::Low;
        for dialect in [ChatDialect::Generic, ChatDialect::OpenAi] {
            req.effort_name = None;
            let body = build_chat_completions_body(&req, "m", dialect, None);
            assert!(body.get("reasoning_effort").is_none());
            req.effort_name = Some("minimal".into());
            let body = build_chat_completions_body(&req, "m", dialect, None);
            assert_eq!(body["reasoning_effort"], "minimal");
        }
        let body = build_chat_completions_body(&req, "m", ChatDialect::Zai, None);
        assert!(body.get("reasoning_effort").is_none());
        assert_eq!(body["thinking"]["type"], "enabled");
    }

    /// z.ai documents `thinking: {"type": "enabled" | "disabled"}`. GLM-5.3
    /// always thinks, so off sends nothing there. Other vendors document no
    /// such field and get none.
    #[test]
    fn zai_thinking_parameter_per_effort() {
        use ReasoningEffort::*;
        for effort in [Low, Medium, High, Xhigh, Max] {
            let mut req = make_request("glm-4.7");
            req.reasoning_effort = effort;
            let body = build_chat_completions_body(&req, "m", ChatDialect::Zai, None);
            assert_eq!(
                body["thinking"],
                serde_json::json!({"type": "enabled"}),
                "{effort}"
            );
            let body = build_chat_completions_body(&req, "m", ChatDialect::Generic, None);
            assert!(body.get("thinking").is_none(), "{effort}");
        }
        let mut req = make_request("glm-4.7");
        req.reasoning_effort = Off;
        let body = build_chat_completions_body(&req, "m", ChatDialect::Zai, None);
        assert_eq!(body["thinking"], serde_json::json!({"type": "disabled"}));
        let body = build_chat_completions_body(&req, "m", ChatDialect::Generic, None);
        assert!(body.get("thinking").is_none(), "{body}");
        let mut req = make_request("glm-5.3");
        req.reasoning_effort = Off;
        let body = build_chat_completions_body(&req, "m", ChatDialect::Zai, None);
        assert!(body.get("thinking").is_none(), "{body}");
    }

    fn reasoning_turn() -> ProviderMessage {
        ProviderMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    text: "First I list. ".to_string(),
                    signature: None,
                    replay: None,
                },
                ContentBlock::Thinking {
                    text: "anthropic reasoning".to_string(),
                    signature: Some("sig".to_string()),
                    replay: None,
                },
                ContentBlock::Thinking {
                    text: "codex reasoning".to_string(),
                    signature: None,
                    replay: Some(ReasoningReplay::OpenaiReasoning {
                        id: None,
                        summary: vec![],
                        encrypted_content: Some("enc".to_string()),
                    }),
                },
                ContentBlock::Text {
                    text: "Listing.".to_string(),
                },
                ContentBlock::Thinking {
                    text: "Then I call ls.".to_string(),
                    signature: None,
                    replay: None,
                },
                ContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "shell".to_string(),
                    input: serde_json::json!({"cmd": "ls"}),
                    preview: None,
                },
            ],
        }
    }

    /// z.ai requires the complete, unmodified `reasoning_content` back in
    /// tool loops. It is the streamed text joined as it arrived; reasoning
    /// from other APIs is left out.
    #[test]
    fn zai_assistant_message_carries_reasoning_content() {
        let mut req = make_request("glm-4.7");
        req.messages = vec![reasoning_turn()];
        let body = build_chat_completions_body(&req, "m", ChatDialect::Zai, None);
        let assistant = &body["messages"][1];
        assert_eq!(assistant["content"], "Listing.");
        assert_eq!(
            assistant["reasoning_content"],
            "First I list. Then I call ls."
        );
        assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
    }

    /// Regression: reasoning used to be folded into the visible `content` of
    /// earlier assistant turns, so the model read its own reasoning back as
    /// something it had said.
    #[test]
    fn reasoning_never_joins_visible_content() {
        let mut req = make_request("deepseek-reasoner");
        req.messages = vec![reasoning_turn()];
        let body = build_chat_completions_body(&req, "m", ChatDialect::Generic, None);
        let assistant = &body["messages"][1];
        assert_eq!(assistant["content"], "Listing.");
        assert!(assistant.get("reasoning_content").is_none(), "{assistant}");
    }

    /// `reasoning_content` deltas stream as thinking, separate from text.
    #[tokio::test]
    async fn reasoning_content_deltas_are_thinking_events() {
        let body = [
            sse_event(&serde_json::json!({
                "choices": [{"delta": {"role": "assistant", "reasoning_content": "Let me "}}]
            })),
            sse_event(&serde_json::json!({
                "choices": [{"delta": {"reasoning_content": "think."}}]
            })),
            sse_event(&serde_json::json!({
                "choices": [{"delta": {"content": "Hello"}}]
            })),
            sse_event(&serde_json::json!({
                "choices": [{"delta": {}, "finish_reason": "stop"}]
            })),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        let response: reqwest::Response =
            http::Response::new(reqwest::Body::from(body.into_bytes())).into();
        let (tx, mut rx) = mpsc::unbounded_channel();
        parse_chat_completions_sse(response, &tx, "test", None)
            .await
            .expect("stream parse failed");
        drop(tx);
        let mut thinking = String::new();
        let mut text = String::new();
        while let Some(Ok(event)) = rx.recv().await {
            match event {
                ProviderEvent::ThinkingDelta { text: t } => thinking.push_str(&t),
                ProviderEvent::TextDelta { text: t } => text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(thinking, "Let me think.");
        assert_eq!(text, "Hello");
    }

    async fn list_models_at(base_url: &str, max_retries: u32) -> ModelListing {
        OpenAiCompatProvider::new(
            base_url.to_string(),
            "m".to_string(),
            Arc::new(crate::credential::StaticKey::new("k")),
            BTreeMap::new(),
            &HttpOptions {
                max_retries,
                ..HttpOptions::default()
            },
        )
        .list_models()
        .await
    }

    /// Spawn a one-shot mock `/models` server that answers the first request
    /// with `status_line` + `body`, then returns the base URL.
    async fn mock_models_endpoint(status_line: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                loop {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        sock.read(&mut buf),
                    )
                    .await
                    {
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => {
                            if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn the_model_list_reports_auth_rejection_distinctly() {
        // 200 with a model list → Ok.
        let ok_url = mock_models_endpoint("200 OK", r#"{"data":[{"id":"m-1"}]}"#).await;
        assert_eq!(
            list_models_at(&ok_url, 0).await,
            ModelListing::Listed(ModelList {
                slugs: vec!["m-1".to_string()],
                ..ModelList::default()
            })
        );

        // 401 → AuthRejected (a key valid for another plan, wrong endpoint).
        let rejected_url = mock_models_endpoint("401 Unauthorized", "{}").await;
        assert_eq!(
            list_models_at(&rejected_url, 0).await,
            ModelListing::AuthRejected
        );

        // 403 → AuthRejected.
        let forbidden_url = mock_models_endpoint("403 Forbidden", "{}").await;
        assert_eq!(
            list_models_at(&forbidden_url, 0).await,
            ModelListing::AuthRejected
        );
    }
    /// A `/models` endpoint that lists a model for `accepts` only, and the keys
    /// it saw.
    async fn models_gate(accepts: &'static str) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_by_server = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut buf = [0u8; 2048];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let head = String::from_utf8_lossy(&head).to_string();
                let auth = head
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                    .and_then(|line| line.split_once(':'))
                    .map(|(_, value)| value.trim().to_string())
                    .unwrap_or_default();
                seen_by_server.lock().unwrap().push(auth.clone());
                let (status, body) = if auth == format!("Bearer {accepts}") {
                    ("200 OK", r#"{"data":[{"id":"m-1"}]}"#)
                } else {
                    ("401 Unauthorized", "{}")
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (url, seen)
    }

    #[tokio::test]
    async fn the_model_list_asks_for_a_new_credential_after_a_401() {
        // The vault rotated the key: the cached one is rejected, the helper
        // prints a good one. The picker must not call that key rejected.
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("helper.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ -e {0}/rotated ]; then echo key-new; else echo key-old; fi\n",
                dir.path().display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let creds = Arc::new(crate::credential::CommandKey::new(
            vec![script.display().to_string()],
            Duration::from_secs(300),
        ));
        let (url, seen) = models_gate("key-new").await;
        let provider = OpenAiCompatProvider::new(
            url,
            "m".into(),
            creds.clone(),
            BTreeMap::new(),
            &HttpOptions {
                max_retries: 0,
                ..HttpOptions::default()
            },
        );
        // The first use caches key-old. Then the vault rotates.
        crate::credential::CredentialSource::credential(creds.as_ref())
            .await
            .unwrap();
        std::fs::write(dir.path().join("rotated"), "").unwrap();

        let listing = provider.list_models().await;

        assert_eq!(
            listing,
            ModelListing::Listed(ModelList {
                slugs: vec!["m-1".to_string()],
                ..ModelList::default()
            })
        );
        assert_eq!(*seen.lock().unwrap(), ["Bearer key-old", "Bearer key-new"]);

        // A key the source cannot improve on is reported as rejected, after
        // one more try and no more.
        let (url, seen) = models_gate("nobody").await;
        let provider = OpenAiCompatProvider::new(
            url,
            "m".into(),
            creds,
            BTreeMap::new(),
            &HttpOptions {
                max_retries: 0,
                ..HttpOptions::default()
            },
        );
        assert_eq!(provider.list_models().await, ModelListing::AuthRejected);
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "the same key is not sent twice"
        );
    }

    #[tokio::test]
    async fn fetch_models_recovers_past_transient_failures() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // A mock OpenAI-compatible /models endpoint that fails the first
        // couple of requests with 503 (a transient error the retry middleware
        // covers) before finally returning a model list. With the retrying
        // client the call recovers and returns the model; the previous
        // `reqwest::Client::new()` returned an empty Vec on the first 503.
        const FAILURES_BEFORE_SUCCESS: u32 = 2;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let base_url = format!("http://{}", addr);

        let attempt = Arc::new(AtomicU32::new(0));
        let attempt_for_server = Arc::clone(&attempt);

        let server = tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };

                // Drain the request headers so the client's write completes
                // before we respond (avoids an early connection reset).
                let mut buf = [0u8; 1024];
                loop {
                    let read = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        sock.read(&mut buf),
                    )
                    .await;
                    match read {
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => {
                            if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        _ => break,
                    }
                }

                let response = {
                    let n = attempt_for_server.fetch_add(1, Ordering::SeqCst);
                    if n < FAILURES_BEFORE_SUCCESS {
                        "HTTP/1.1 503 Service Unavailable\r\n\
                         Content-Length: 0\r\n\
                         Connection: close\r\n\
                         \r\n"
                            .to_owned()
                    } else {
                        let body = r#"{"data":[{"id":"retried-model"}]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\n\
                             Content-Type: application/json\r\n\
                             Content-Length: {}\r\n\
                             Connection: close\r\n\
                             \r\n{}",
                            body.len(),
                            body,
                        )
                    }
                };
                let _ = sock.write_all(response.as_bytes()).await;
                let _ = sock.flush().await;
            }
        });

        let listing = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            list_models_at(&base_url, 3),
        )
        .await
        .expect("model fetch timed out");
        let ModelListing::Listed(ModelList { slugs: models, .. }) = listing else {
            panic!("expected a model list, got {listing:?}");
        };

        server.abort();

        assert_eq!(
            attempt.load(Ordering::SeqCst),
            FAILURES_BEFORE_SUCCESS + 1,
            "client should have retried past the transient 503 responses"
        );
        assert!(
            models.iter().any(|m| m == "retried-model"),
            "expected the retrying client to recover and return the model, got {:?}",
            models,
        );
    }

    /// The response format on each dialect's wire: the generic dialect takes
    /// the schema itself, z.ai's takes only `json_object`, and a request
    /// without one sends nothing.
    #[test]
    fn the_response_format_follows_the_dialect() {
        let format = crate::JsonSchemaFormat {
            name: "review_verdict".to_string(),
            schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["decision"],
                "properties": {"decision": {"type": "string"}},
            }),
            strict: true,
        };
        let mut req = make_request("glm-4.7");
        req.response_format = Some(format);
        let generic = build_chat_completions_body(
            &req,
            "m",
            ChatDialect::Generic,
            req.response_format.as_ref(),
        );
        assert_eq!(
            generic["response_format"],
            serde_json::json!({
                "type": "json_schema",
                "json_schema": {
                    "name": "review_verdict",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["decision"],
                        "properties": {"decision": {"type": "string"}},
                    },
                },
            })
        );
        let zai =
            build_chat_completions_body(&req, "m", ChatDialect::Zai, req.response_format.as_ref());
        assert_eq!(
            zai["response_format"],
            serde_json::json!({"type": "json_object"})
        );
        let none = build_chat_completions_body(&make_request("m"), "m", ChatDialect::Generic, None);
        assert!(none.get("response_format").is_none());
    }

    /// An endpoint that answers the schema with a 400 naming the parameter
    /// gets the same request again without it, and the provider reports no
    /// support from then on.
    #[tokio::test]
    async fn a_400_naming_the_format_drops_it_once_and_for_all() {
        use rb_testing::wire::{Reply, Script, Wire, WireServer};

        let server = WireServer::start(
            Script::new()
                .reply(Reply::Http {
                    status: 400,
                    body: r#"{"error":{"message":"Unknown parameter: 'response_format'"}}"#
                        .to_string(),
                })
                .text("plain answer"),
        )
        .await;
        let provider = OpenAiCompatProvider::new(
            server.base_url(Wire::OpenAiChat),
            "glm-4.7".to_string(),
            Arc::new(crate::credential::StaticKey::new("token")),
            BTreeMap::new(),
            &crate::kinds::HttpOptions::default(),
        );
        let mut request = make_request("glm-4.7");
        request.response_format = Some(crate::JsonSchemaFormat {
            name: "review_verdict".to_string(),
            schema: serde_json::json!({"type": "object"}),
            strict: true,
        });

        let mut stream = Provider::send(&provider, request).await.unwrap();
        let mut text = String::new();
        while let Some(event) = futures_util::StreamExt::next(&mut stream).await {
            if let crate::ProviderEvent::TextDelta { text: delta } = event.unwrap() {
                text.push_str(&delta);
            }
        }
        assert_eq!(text, "plain answer");
        assert_eq!(server.request_count(), 2, "the first request was retried");
        assert!(server.requests()[0]["response_format"].is_object());
        assert!(server.requests()[1].get("response_format").is_none());
        assert_eq!(
            provider.response_format_support("glm-4.7"),
            crate::ResponseFormatSupport::None
        );
    }
}
