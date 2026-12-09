use crate::credential::{
    CredentialSource, add_extra_headers, credential_headers, put_header, send_with_credential,
};
use crate::error::ProviderError;
use crate::kinds::HttpOptions;
use crate::model_text;
use crate::sse::{PumpEnd, SseEvent, SseReader, pump};
use crate::transport;
use crate::{
    ChannelStream, DEFAULT_MAX_OUTPUT_TOKENS, FormatGate, ImageBytes, JsonSchemaFormat, ModelCaps,
    Provider, ProviderEvent, ProviderEventStream, ProviderMessage, ProviderRequest,
    ReasoningEffort, ReasoningReplay, ResponseFormatSupport, StopReason, Usage,
    rejected_response_format,
};
use anyhow::Result;
use async_trait::async_trait;
use rb_schema::transcript::{ContentBlock, ImageRef, Role};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Where the API lives unless a provider entry says otherwise.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Names this provider in error messages.
const PROVIDER: &str = "Anthropic";

/// The API accepts at most this many `cache_control` breakpoints per request.
const MAX_CACHE_BREAKPOINTS: usize = 4;

pub const DEFAULT_MODEL: &str = "claude-sonnet-4-5";

type EventSender = mpsc::UnboundedSender<Result<ProviderEvent>>;

#[derive(Clone, Debug)]
pub struct AnthropicProvider {
    creds: Arc<dyn CredentialSource>,
    /// The full URL of the messages endpoint.
    endpoint: String,
    default_model: String,
    client: reqwest::Client,
    http: HttpOptions,
    headers: BTreeMap<String, String>,
    /// Remembers an `output_config.format` the endpoint refused with a 400.
    format: FormatGate,
}

/// The messages endpoint under `base_url`, which may be the host alone
/// (`https://api.anthropic.com`, how `ANTHROPIC_BASE_URL` is usually
/// written) or end in `/v1`.
fn messages_endpoint(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1/messages") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

impl AnthropicProvider {
    pub fn new(
        base_url: Option<&str>,
        model: &str,
        creds: Arc<dyn CredentialSource>,
        headers: BTreeMap<String, String>,
        http: &HttpOptions,
    ) -> Self {
        let default_model = if model.is_empty() {
            DEFAULT_MODEL.to_string()
        } else {
            model.to_string()
        };
        let endpoint = messages_endpoint(base_url.unwrap_or(DEFAULT_BASE_URL));

        tracing::info!(model = %default_model, endpoint = %endpoint, "initializing Anthropic provider");

        Self {
            creds,
            endpoint,
            default_model,
            client: http.streaming_client(),
            http: http.clone(),
            headers,
            format: FormatGate::default(),
        }
    }

    /// Whether the endpoint is Anthropic's own. Anthropic-compatible
    /// third-party endpoints (z.ai's `/api/anthropic`, gateways) follow the
    /// Messages wire but not everything it grows, so a structured-output
    /// parameter is sent to the first-party endpoint alone.
    fn first_party(&self) -> bool {
        url::Url::parse(&self.endpoint)
            .ok()
            .and_then(|url| {
                url.host_str()
                    .map(|host| host.eq_ignore_ascii_case("api.anthropic.com"))
            })
            .unwrap_or(false)
    }

    /// Send `body` and wait for the response head.
    async fn post(
        &self,
        body: &Value,
        beta: Option<&str>,
        stream: crate::transport::StreamOptions,
    ) -> std::result::Result<reqwest::Response, ProviderError> {
        let response = send_with_credential(PROVIDER, self.creds.as_ref(), stream, |credential| {
            let mut headers = credential_headers(credential, Some("x-api-key"))?;
            put_header(&mut headers, "anthropic-version", ANTHROPIC_VERSION, false)?;
            if let Some(beta) = beta {
                put_header(&mut headers, "anthropic-beta", beta, false)?;
            }
            add_extra_headers(&mut headers, &self.headers)?;
            Ok(self.client.post(&self.endpoint).headers(headers).json(body))
        })
        .await?;
        transport::ensure_success(PROVIDER, response).await
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        // The structured-output parameter goes to the first-party endpoint
        // alone, and an endpoint that refused it never sees it again, so
        // those requests keep the reply-shape contract in prompt text.
        let format = (self.first_party() && !self.format.rejected())
            .then(|| request.response_format.clone())
            .flatten();
        let mut body = anthropic_transform(&request, &self.default_model, format.as_ref());
        let beta = anthropic_beta(&request, &self.default_model, &body);

        tracing::info!(model = %request.model, url = %self.endpoint, "sending request to Anthropic");

        let stream = self.http.stream.for_request(&request.transport);
        let response = match self.post(&body, beta.as_deref(), stream).await {
            Ok(response) => response,
            Err(error) => {
                if format.is_none() || !rejected_response_format(&error, OUTPUT_CONFIG_NEEDLES) {
                    return Err(error.into());
                }
                if self.format.mark_rejected() {
                    tracing::info!(
                        "the endpoint refused the structured-output parameter; \
                         sending the rest of this daemon's requests without it"
                    );
                }
                body = anthropic_transform(&request, &self.default_model, None);
                self.post(&body, beta.as_deref(), stream).await?
            }
        };

        let (tx, rx) = mpsc::unbounded_channel::<Result<ProviderEvent>>();
        let idle_timeout = stream.idle_timeout;

        tokio::spawn(async move {
            if let Err(err) = parse_anthropic_sse(response, &tx, idle_timeout).await {
                let _ = tx.send(Err(err));
            }
        });

        Ok(Box::pin(ChannelStream::new(rx)))
    }

    /// The Messages API takes the schema as `output_config.format` (no name,
    /// no strictness flag — the schema is enforced as given), which the
    /// first-party endpoint accepts; see [`Self::first_party`] for the rest.
    fn response_format_support(&self, _model: &str) -> ResponseFormatSupport {
        if self.first_party() && !self.format.rejected() {
            ResponseFormatSupport::Schema
        } else {
            ResponseFormatSupport::None
        }
    }
}

fn sanitize_tool_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether the request opted into prompt caching: the prompt assembler
/// flagged a stable system prefix. Without one there is nothing worth a
/// cache write, and marking the conversation anyway would pay the write
/// premium on every request for entries no later request can read.
fn caching_enabled(req: &ProviderRequest) -> bool {
    req.system.iter().any(|b| b.cache)
}

fn ephemeral() -> Value {
    json!({"type": "ephemeral"})
}

/// Build the Anthropic `system` array from the request's system blocks.
///
/// `breakpoints` is how many cache breakpoints the system prompt may use.
/// They go to the last blocks flagged as ending a stable prefix: the last
/// one caches the whole stable prompt, and an earlier one keeps the part
/// before it readable when a later block changes.
fn build_anthropic_system(req: &ProviderRequest, breakpoints: usize) -> Vec<Value> {
    // The API rejects empty text blocks, so they are neither sent nor marked.
    let blocks = || {
        req.system
            .iter()
            .enumerate()
            .filter(|(_, block)| !block.text.is_empty())
    };
    let marked: Vec<usize> = blocks()
        .rev()
        .filter(|(_, block)| block.cache)
        .map(|(index, _)| index)
        .take(breakpoints)
        .collect();
    blocks()
        .map(|(index, block)| {
            let mut obj = json!({"type": "text", "text": block.text});
            if marked.contains(&index) {
                obj["cache_control"] = ephemeral();
            }
            obj
        })
        .collect()
}

/// Build the Anthropic `tools` array from the request's tool descriptors.
fn build_anthropic_tools(req: &ProviderRequest) -> Vec<Value> {
    req.tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.input_schema,
            })
        })
        .collect()
}

/// Transform one `Role::User` transcript message into its Anthropic content
/// blocks.
fn transform_user_message(msg: &ProviderMessage, images: &ImageBytes) -> Vec<Value> {
    let mut content_blocks: Vec<Value> = Vec::new();

    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                if text.is_empty() {
                    continue;
                }
                content_blocks.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::FileMention { .. } => {
                if let Some(rendered) = model_text::file_mention(block) {
                    content_blocks.push(json!({"type": "text", "text": rendered}));
                }
            }
            ContentBlock::MonitorNotice { .. } => {
                if let Some(rendered) = model_text::monitor_notice(block) {
                    content_blocks.push(json!({"type": "text", "text": rendered}));
                }
            }
            ContentBlock::JobNotice { .. } => {
                if let Some(rendered) = model_text::job_notice(block) {
                    content_blocks.push(json!({"type": "text", "text": rendered}));
                }
            }
            ContentBlock::AgentNotice { .. } => {
                if let Some(rendered) = model_text::agent_notice(block) {
                    content_blocks.push(json!({"type": "text", "text": rendered}));
                }
            }
            ContentBlock::ResourceMention { .. } => {
                if let Some(rendered) = model_text::resource_mention(block) {
                    content_blocks.push(json!({"type": "text", "text": rendered}));
                }
            }
            ContentBlock::SkillInvocation { prompt, .. } => {
                content_blocks.push(json!({"type": "text", "text": prompt}));
            }
            ContentBlock::Image(image) => {
                // Named first, so the user's `[Image #1]` points at it.
                content_blocks
                    .push(json!({"type": "text", "text": model_text::image_label(image)}));
                content_blocks.push(image_block(image, images));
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

    content_blocks
}

/// Transform one `Role::Assistant` transcript message into its Anthropic
/// content blocks (text, thinking, and tool_use).
fn transform_assistant_message(msg: &ProviderMessage) -> Vec<Value> {
    let mut content_blocks: Vec<Value> = Vec::new();

    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                if text.is_empty() {
                    continue;
                }
                content_blocks.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::Thinking {
                text,
                signature,
                replay,
            } => {
                // Thinking goes back exactly as the API returned it, empty
                // text included (the signature carries the reasoning). Only
                // Anthropic's own blocks qualify: reasoning from another
                // provider, or from a reply cut off before its signature
                // arrived, cannot be verified and would fail the request.
                match (signature, replay) {
                    (Some(signature), _) => content_blocks.push(json!({
                        "type": "thinking",
                        "thinking": text,
                        "signature": signature,
                    })),
                    (None, Some(ReasoningReplay::AnthropicRedacted { data })) => {
                        content_blocks.push(json!({
                            "type": "redacted_thinking",
                            "data": data,
                        }));
                    }
                    _ => {}
                }
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                let wire_id = sanitize_tool_id(id);
                content_blocks.push(json!({
                    "type": "tool_use",
                    "id": wire_id,
                    "name": name,
                    "input": input,
                }));
            }
            ContentBlock::ToolResult { .. } => {}
            // File mentions only ride on user messages; nothing
            // to emit on the assistant side.
            ContentBlock::FileMention { .. } => {}
            // Skill invocations only ride on user messages.
            ContentBlock::SkillInvocation { .. } => {}
            // Monitor and job notices only ride on user (wake) messages.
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

    content_blocks
}

/// The Anthropic `image` block for `image`, or a text block saying why not.
fn image_block(image: &ImageRef, images: &ImageBytes) -> Value {
    use base64::Engine as _;
    match images.get(&image.hash) {
        Some(bytes) => json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": image.media_type,
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
            },
        }),
        None => json!({"type": "text", "text": model_text::image_unavailable(image)}),
    }
}

/// Transform the `tool_result` blocks of one `Role::Tool` transcript message.
fn transform_tool_results(msg: &ProviderMessage, images: &ImageBytes) -> Vec<Value> {
    let mut content_blocks: Vec<Value> = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::ToolResult {
                tool_use_id,
                output,
                is_error,
                cleared_at,
                images: result_images,
                ..
            } => {
                let wire_id = sanitize_tool_id(tool_use_id);
                let text = model_text::tool_output(output, *cleared_at);
                // Images ride in the result's own content array. A cleared
                // result has none: the compaction dropped them with the text.
                let content = if result_images.is_empty() || cleared_at.is_some() {
                    Value::from(text)
                } else {
                    let mut parts = vec![json!({"type": "text", "text": text})];
                    for image in result_images {
                        parts.push(json!({"type": "text", "text": model_text::image_label(image)}));
                        parts.push(image_block(image, images));
                    }
                    Value::Array(parts)
                };
                let mut obj = json!({
                    "type": "tool_result",
                    "tool_use_id": wire_id,
                    "content": content,
                });
                if *is_error {
                    obj["is_error"] = Value::Bool(true);
                }
                content_blocks.push(obj);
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
    content_blocks
}

/// Append `blocks` to the wire transcript as a `role` message, merging into
/// the previous message when it has the same role.
///
/// The API wants user and assistant turns to alternate, and wants every
/// `tool_result` answering a parallel `tool_use` batch in the one user
/// message that follows the assistant turn. The transcript does not always
/// alternate: each tool result is recorded as its own message, and a turn
/// that was cancelled or failed leaves a user message without a reply in
/// front of the next user message. Merging keeps the request valid in every
/// case, and puts tool results ahead of any user text that follows them,
/// which is the order the API requires.
fn push_message(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        content.extend(blocks);
        return;
    }
    messages.push(json!({"role": role, "content": blocks}));
}

/// The `anthropic-beta` value that lets a system message carry `clear_at`.
const SYSTEM_CLEAR_AT_BETA: &str = "mid-conversation-system-clear-at-2026-08-21";

/// The request's transcript as the Anthropic `messages` array.
fn build_anthropic_messages(req: &ProviderRequest) -> Vec<Value> {
    let names = model_text::tool_names(&req.messages);
    let mut messages: Vec<Value> = Vec::new();
    for (index, msg) in req.messages.iter().enumerate() {
        match msg.role {
            Role::User => push_message(
                &mut messages,
                "user",
                transform_user_message(msg, &req.images),
            ),
            Role::Assistant => {
                push_message(&mut messages, "assistant", transform_assistant_message(msg));
            }
            // Tool results travel as user-role content.
            Role::Tool => push_message(
                &mut messages,
                "user",
                transform_tool_results(msg, &req.images),
            ),
            Role::System => {}
            Role::Note => push_note(req, index, &names, &mut messages),
        }
    }
    messages
}

/// Append the note message at `index` of the request.
///
/// It becomes a `role: "system"` message where the model takes one and the
/// API allows it there: right after a user message (the user's text or the
/// results of a batch), and last or followed by the model's reply. Anywhere
/// else, and for a model without system messages, its reminders are text
/// blocks at the end of the user message before it, after any
/// `tool_result` blocks, or open a user message of their own after the
/// model's reply. A system message after an assistant message is a 400, so a
/// wake or a continuation always renders as text.
///
/// A note that quotes untrusted text (job or monitor output, a child agent's
/// reply, a client's note) is never a system message: it goes out as user
/// text, so the model does not rank what it quotes above the user.
///
/// A `Cleared` note the model replied to keeps going out, still a system
/// message with `clear_at`: the API clears it at no cost, and dropping it
/// would edit history (plugins 17.3). A spent steering hint is the exception
/// when it cannot be cleared by the API: it must not turn into user text.
fn push_note(
    req: &ProviderRequest,
    index: usize,
    names: &std::collections::HashMap<&str, &str>,
    messages: &mut Vec<Value>,
) {
    let msg = &req.messages[index];
    if model_text::note_went_unanswered(&req.messages, index) {
        return;
    }
    let after_user = messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("user");
    let before_reply = req.messages[index + 1..]
        .iter()
        .find(|m| m.role != Role::System)
        .is_none_or(|m| m.role == Role::Assistant);
    let system_clear = req.note_render == crate::NoteRender::System
        && after_user
        && before_reply
        && !model_text::note_is_untrusted(msg)
        && req.note_clear_at;
    if model_text::is_steering_context(msg)
        && model_text::note_is_spent(&req.messages, index)
        && !system_clear
    {
        return;
    }
    let blocks: Vec<Value> = model_text::note_texts(msg, names)
        .into_iter()
        .map(|text| json!({"type": "text", "text": text}))
        .collect();
    if blocks.is_empty() {
        return;
    }
    if req.note_render == crate::NoteRender::System
        && after_user
        && before_reply
        && !model_text::note_is_untrusted(msg)
    {
        let mut message = json!({"role": "system", "content": blocks});
        if system_clear && model_text::note_is_cleared(msg) {
            message["clear_at"] = Value::from("next_user_message");
        }
        messages.push(message);
        return;
    }
    push_message(messages, "user", blocks);
}

/// Put a cache breakpoint on the last block of the conversation, whatever
/// its type. Returns whether a block was marked.
///
/// In a tool loop the conversation ends in tool results, so a breakpoint
/// limited to user text would leave everything after the last typed message
/// uncached. Marking the final block lets each request read the whole
/// previous request from the cache and write only what was added since.
/// Thinking blocks cannot carry `cache_control`, so the search walks back to
/// the nearest block that can. Neither can a system message in the
/// conversation, and one that is cleared is not cached at all, so the mark
/// goes on the message before it.
fn mark_conversation_tail(messages: &mut [Value]) -> bool {
    for message in messages.iter_mut().rev() {
        if message.get("role").and_then(Value::as_str) == Some("system") {
            continue;
        }
        let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in blocks.iter_mut().rev() {
            let kind = block.get("type").and_then(Value::as_str);
            if matches!(kind, Some("thinking" | "redacted_thinking")) {
                continue;
            }
            block["cache_control"] = ephemeral();
            return true;
        }
    }
    false
}

pub fn anthropic_transform(
    req: &ProviderRequest,
    default_model: &str,
    format: Option<&JsonSchemaFormat>,
) -> Value {
    let model = if req.model.is_empty() {
        default_model.to_string()
    } else {
        req.model.clone()
    };

    let mut messages = build_anthropic_messages(req);
    let mut tools = build_anthropic_tools(req);

    // Prompt caching is a prefix match over tools, then system, then
    // messages. Breakpoints go where the prefix stops changing: the end of
    // the conversation, the end of the tool list, and the end of the stable
    // system prompt. The conversation tail comes first because it is the
    // one that pays off on every request of a tool loop.
    let mut breakpoints = if caching_enabled(req) {
        MAX_CACHE_BREAKPOINTS
    } else {
        0
    };
    if breakpoints > 0 && mark_conversation_tail(&mut messages) {
        breakpoints -= 1;
    }
    if breakpoints > 0
        && let Some(last_tool) = tools.last_mut()
    {
        // Tools render before the system prompt. Their own breakpoint keeps
        // them cached when only the system prompt changes.
        last_tool["cache_control"] = ephemeral();
        breakpoints -= 1;
    }
    let system = build_anthropic_system(req, breakpoints);

    // The Messages API rejects a request without `max_tokens`.
    let max_tokens = req.max_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    let model_thinking = ModelThinking::of(&model);
    let reasoning = model_thinking.params(req.reasoning_effort, max_tokens);

    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "max_tokens": max_tokens,
    });

    // Current models reject any non-default sampling value, and older ones
    // reject `temperature` while thinking is on. Omit the field rather than
    // coerce it to a value that changes sampling.
    if let Some(temp) = req.temperature
        && model_thinking.sampling
        && !reasoning.thinks()
    {
        body["temperature"] = Value::from(temp);
    }

    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }

    if !tools.is_empty() {
        body["tools"] = Value::Array(tools);
    }

    if let Some(thinking) = reasoning.thinking {
        body["thinking"] = thinking;
    }
    if let Some(effort) = reasoning.effort {
        body["output_config"] = json!({"effort": effort});
    }
    // Structured output: the schema under `output_config.format`, merged
    // with the `effort` the reasoning settings may have put there. The
    // Messages API takes no name and no strictness flag, and rejects the
    // constraint keywords, so the schema goes through
    // [`anthropic_schema`](crate::structured::anthropic_schema) first.
    if let Some(format) = format {
        let mut config = body
            .get("output_config")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        config.insert(
            "format".to_string(),
            json!({"type": "json_schema", "schema": crate::structured::anthropic_schema(&format.schema)}),
        );
        body["output_config"] = Value::Object(config);
    }

    body
}

/// What a 400 that refuses the structured-output parameter names: the
/// parameter it sits in, or the format itself.
const OUTPUT_CONFIG_NEEDLES: &[&str] = &["output_config", "output_format", "json_schema"];

/// The `anthropic-beta` header a request needs, if any: the betas it uses,
/// comma-separated. `body` is the request's body from [`anthropic_transform`],
/// read for the features its messages use rather than built a second time.
pub fn anthropic_beta(req: &ProviderRequest, default_model: &str, body: &Value) -> Option<String> {
    let model = if req.model.is_empty() {
        default_model
    } else {
        &req.model
    };
    let max_tokens = req.max_tokens.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    let thinking = ModelThinking::of(model)
        .params(req.reasoning_effort, max_tokens)
        .beta;
    let clear_at = body["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(|m| m.get("clear_at").is_some()));
    let betas: Vec<&str> = thinking
        .into_iter()
        .chain(clear_at.then_some(SYSTEM_CLEAR_AT_BETA))
        .collect();
    (!betas.is_empty()).then(|| betas.join(","))
}

/// What a Claude model accepts that decides how notes reach it, or `None`
/// for a model this table does not know. Per Anthropic's documentation of
/// mid-conversation system messages: Claude Opus 4.8 and later Opus models,
/// Claude Sonnet 5.5, Fable and Mythos take them, and the same models take
/// `clear_at` (behind its beta). Claude Sonnet 5 does not.
pub fn model_caps(model: &str) -> Option<ModelCaps> {
    const YES: ModelCaps = ModelCaps {
        system_messages: true,
        system_clear_at: true,
    };
    const NO: ModelCaps = ModelCaps {
        system_messages: false,
        system_clear_at: false,
    };
    let id = ClaudeModelId::parse(model)?;
    let version = (id.major, id.minor);
    match id.family {
        "fable" | "mythos" if !id.preview => Some(YES),
        "opus" if version >= (4, 8) => Some(YES),
        "sonnet" if version >= (5, 5) => Some(YES),
        "opus" | "sonnet" => Some(NO),
        "haiku" if version <= (4, 5) => Some(NO),
        _ => None,
    }
}

/// Lets models that only have extended thinking think between tool calls.
/// Adaptive thinking does this without a header.
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";

/// The smallest `budget_tokens` the API accepts.
const MIN_THINKING_BUDGET: u32 = 1024;

/// How a model takes reasoning settings. Per Anthropic's thinking
/// documentation ("Thinking support, defaults, and rejected configurations
/// by model" and the effort availability table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThinkingStyle {
    /// Adaptive thinking that cannot be turned off; `disabled` is a 400.
    /// Claude Opus 5.5, Fable, Mythos.
    AlwaysOn,
    /// Adaptive thinking, turned off with `between_tools`. Claude Sonnet 5.5.
    BetweenTools,
    /// Adaptive thinking that `disabled` turns off. Claude Opus 4.6 to 5,
    /// Sonnet 4.6 and 5.
    Adaptive,
    /// Only extended thinking with a token budget. Claude 4.5 and earlier.
    Budget {
        /// Accepts `output_config.effort` (Claude Opus 4.5 only).
        effort: bool,
        /// Thinks between tool calls with the interleaved-thinking beta.
        interleaved: bool,
    },
    /// No thinking at all.
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ModelThinking {
    style: ThinkingStyle,
    /// Accepts effort `xhigh`.
    xhigh: bool,
    /// Accepts effort `max`.
    max: bool,
    /// Accepts non-default `temperature`.
    sampling: bool,
}

/// What a request sends for reasoning.
#[derive(Debug, Default, PartialEq)]
struct ThinkingParams {
    thinking: Option<Value>,
    effort: Option<&'static str>,
    beta: Option<&'static str>,
}

impl ThinkingParams {
    /// Whether the request turns thinking on.
    fn thinks(&self) -> bool {
        self.thinking
            .as_ref()
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|kind| matches!(kind, "adaptive" | "enabled"))
    }
}

impl ModelThinking {
    /// Classify a model id: `claude-opus-5-5`, `claude-sonnet-4-5-20250929`,
    /// `claude-3-7-sonnet-latest`, or a platform form such as
    /// `us.anthropic.claude-opus-4-5-20251101-v1:0`. A model this table does
    /// not know is taken to behave like the newest ones.
    fn of(model: &str) -> Self {
        const NEWEST: ModelThinking = ModelThinking {
            style: ThinkingStyle::AlwaysOn,
            xhigh: true,
            max: true,
            sampling: false,
        };
        let budget = |effort, interleaved| ModelThinking {
            style: ThinkingStyle::Budget {
                effort,
                interleaved,
            },
            xhigh: false,
            max: false,
            sampling: true,
        };
        let adaptive = |xhigh, sampling| ModelThinking {
            style: ThinkingStyle::Adaptive,
            xhigh,
            max: true,
            sampling,
        };
        let none = ModelThinking {
            style: ThinkingStyle::None,
            xhigh: false,
            max: false,
            sampling: true,
        };

        let Some(id) = ClaudeModelId::parse(model) else {
            return NEWEST;
        };
        let version = (id.major, id.minor);
        match id.family {
            "fable" => NEWEST,
            "mythos" if id.preview => ModelThinking {
                xhigh: false,
                ..NEWEST
            },
            "mythos" => NEWEST,
            "opus" => match version {
                v if v >= (5, 5) => NEWEST,
                v if v >= (4, 7) => adaptive(true, false),
                (4, 6) => adaptive(false, true),
                (4, 5) => budget(true, true),
                (4, _) => budget(false, true),
                _ => none,
            },
            "sonnet" => match version {
                v if v >= (5, 5) => ModelThinking {
                    style: ThinkingStyle::BetweenTools,
                    ..NEWEST
                },
                v if v >= (5, 0) => adaptive(true, false),
                (4, 6) => adaptive(false, true),
                (4, _) => budget(false, true),
                (3, 7) => budget(false, false),
                _ => none,
            },
            "haiku" => match version {
                (4, 5) => budget(false, false),
                v if v > (4, 5) => NEWEST,
                _ => none,
            },
            _ => NEWEST,
        }
    }

    /// The effort level this model accepts that is nearest to `effort`.
    fn clamp(&self, effort: ReasoningEffort) -> ReasoningEffort {
        match effort {
            ReasoningEffort::Max if !self.max => self.clamp(ReasoningEffort::Xhigh),
            ReasoningEffort::Xhigh if !self.xhigh => ReasoningEffort::High,
            other => other,
        }
    }

    /// Reasoning settings for one request. `max_tokens` bounds a thinking
    /// budget: the budget must stay below it and leave room for the reply.
    fn params(&self, effort: ReasoningEffort, max_tokens: u32) -> ThinkingParams {
        let effort = self.clamp(effort);
        // `display: summarized` streams readable reasoning. Current models
        // default to `omitted`, which streams none.
        let adaptive = || Some(json!({"type": "adaptive", "display": "summarized"}));
        let level = (effort != ReasoningEffort::Off).then(|| effort.as_str());
        match self.style {
            ThinkingStyle::AlwaysOn => match level {
                // Thinking stays on. The lowest effort is the closest to off.
                None => ThinkingParams {
                    effort: Some(ReasoningEffort::Low.as_str()),
                    ..Default::default()
                },
                Some(level) => ThinkingParams {
                    thinking: adaptive(),
                    effort: Some(level),
                    beta: None,
                },
            },
            ThinkingStyle::BetweenTools | ThinkingStyle::Adaptive => match level {
                // Effort is left at the model's default (`high`), which both
                // `between_tools` and `disabled` accept.
                None => ThinkingParams {
                    thinking: Some(if self.style == ThinkingStyle::BetweenTools {
                        json!({"type": "between_tools"})
                    } else {
                        json!({"type": "disabled"})
                    }),
                    ..Default::default()
                },
                Some(level) => ThinkingParams {
                    thinking: adaptive(),
                    effort: Some(level),
                    beta: None,
                },
            },
            ThinkingStyle::Budget {
                effort: takes_effort,
                interleaved,
            } => {
                let effort_field = level.filter(|_| takes_effort);
                let budget = thinking_budget(effort).min(max_tokens / 2);
                if level.is_none() || budget < MIN_THINKING_BUDGET {
                    return ThinkingParams {
                        effort: effort_field,
                        ..Default::default()
                    };
                }
                ThinkingParams {
                    thinking: Some(json!({"type": "enabled", "budget_tokens": budget})),
                    effort: effort_field,
                    beta: interleaved.then_some(INTERLEAVED_THINKING_BETA),
                }
            }
            ThinkingStyle::None => ThinkingParams::default(),
        }
    }
}

/// The thinking budget for a model that takes one. The documentation
/// suggests starting near the 1,024 minimum for simple tasks, at 16,000 or
/// more for complex ones, and warns that budgets above 32k run long.
fn thinking_budget(effort: ReasoningEffort) -> u32 {
    match effort {
        ReasoningEffort::Off => 0,
        ReasoningEffort::Low => 4_096,
        ReasoningEffort::Medium => 16_384,
        ReasoningEffort::High | ReasoningEffort::Xhigh | ReasoningEffort::Max => 32_000,
    }
}

/// The parts of a Claude model id that decide its thinking support.
#[derive(Debug, PartialEq, Eq)]
struct ClaudeModelId<'a> {
    family: &'a str,
    major: u32,
    minor: u32,
    /// `claude-mythos-preview`.
    preview: bool,
}

impl<'a> ClaudeModelId<'a> {
    fn parse(model: &'a str) -> Option<Self> {
        let start = model.find("claude-")? + "claude-".len();
        let rest = &model[start..];
        let rest = rest.split(['@', ':']).next().unwrap_or(rest);
        let parts: Vec<&str> = rest.split('-').collect();
        // A version part is a short number. Eight digits is a date.
        let version = |part: Option<&&str>| {
            part.filter(|p| !p.is_empty() && p.len() <= 2)
                .and_then(|p| p.parse::<u32>().ok())
        };
        if let Some(major) = version(parts.first()) {
            // Older ids put the version first: `claude-3-7-sonnet-…`.
            let minor = version(parts.get(1));
            let family_at = if minor.is_some() { 2 } else { 1 };
            let family = parts.get(family_at)?;
            return Some(Self {
                family,
                major,
                minor: minor.unwrap_or(0),
                preview: false,
            });
        }
        let family = parts.first()?;
        if parts.get(1) == Some(&"preview") {
            return Some(Self {
                family,
                major: 0,
                minor: 0,
                preview: true,
            });
        }
        let major = version(parts.get(1))?;
        Some(Self {
            family,
            major,
            minor: version(parts.get(2)).unwrap_or(0),
            preview: false,
        })
    }
}

#[derive(Default)]
enum BlockState {
    #[default]
    None,
    Text,
    /// A `thinking` block. Its text and signature are collected so the
    /// whole block can be handed over when it ends.
    Thinking {
        text: String,
        signature: String,
    },
    ToolUse {
        id: String,
    },
}

/// Token counts as the Messages API reports them.
#[derive(Default)]
struct RawUsage {
    input: Option<u64>,
    output: Option<u64>,
    cache_creation: Option<u64>,
    cache_read: Option<u64>,
    /// `output_tokens_details.thinking_tokens`, part of `output`.
    thinking: Option<u64>,
}

impl RawUsage {
    /// Fold in a `usage` object. `message_start` carries the prompt counts
    /// and `message_delta` the output count, but the counts are cumulative
    /// and `message_delta` may repeat the prompt counts, so a reported field
    /// replaces the earlier value. Adding them up would double the prompt.
    fn merge(&mut self, usage: &Value) {
        let read = |name: &str| usage.get(name).and_then(Value::as_u64);
        if let Some(n) = read("input_tokens") {
            self.input = Some(n);
        }
        if let Some(n) = read("output_tokens") {
            self.output = Some(n);
        }
        if let Some(n) = read("cache_creation_input_tokens") {
            self.cache_creation = Some(n);
        }
        if let Some(n) = read("cache_read_input_tokens") {
            self.cache_read = Some(n);
        }
        if let Some(n) = usage
            .get("output_tokens_details")
            .and_then(|details| details.get("thinking_tokens"))
            .and_then(Value::as_u64)
        {
            self.thinking = Some(n);
        }
    }

    /// Convert to the shared [`Usage`] shape. Anthropic's `input_tokens`
    /// counts only the prompt tokens that were neither read from nor written
    /// to the cache, so the whole prompt is the sum of all three counts.
    fn into_usage(self) -> Option<Usage> {
        if self.input.is_none()
            && self.output.is_none()
            && self.cache_creation.is_none()
            && self.cache_read.is_none()
        {
            return None;
        }
        let to_u32 = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
        let prompt = self
            .input
            .unwrap_or(0)
            .saturating_add(self.cache_creation.unwrap_or(0))
            .saturating_add(self.cache_read.unwrap_or(0));
        Some(Usage {
            input_tokens: to_u32(prompt),
            output_tokens: to_u32(self.output.unwrap_or(0)),
            cache_creation_tokens: self.cache_creation.map(to_u32),
            cache_creation_estimated: false,
            cache_read_tokens: self.cache_read.map(to_u32),
            reasoning_tokens: self.thinking.map(to_u32),
        })
    }
}

/// Parser state for one streamed response.
#[derive(Default)]
struct AnthropicStream {
    block: BlockState,
    stop_reason: Option<String>,
    usage: RawUsage,
    /// `message_stop` arrived.
    finished: bool,
}

pub async fn parse_anthropic_sse(
    response: reqwest::Response,
    tx: &EventSender,
    idle_timeout: Option<Duration>,
) -> Result<()> {
    let _ = tx.send(Ok(ProviderEvent::MessageStart));

    let mut reader = SseReader::new(Box::pin(response.bytes_stream()), PROVIDER, idle_timeout);
    let mut state = AnthropicStream::default();
    let end = pump(&mut reader, tx, |event| state.handle(&event, tx)).await?;
    if end == PumpEnd::ConsumerGone {
        return Ok(());
    }

    // The response is complete once `message_stop` or a stop reason has
    // arrived. A body that ends before either was cut off, and passing it on
    // as a finished reply would hide the failure behind a truncated answer.
    if !state.finished && state.stop_reason.is_none() {
        return Err(ProviderError::incomplete_stream(PROVIDER).into());
    }

    let _ = tx.send(Ok(ProviderEvent::MessageStop {
        stop_reason: map_stop_reason(state.stop_reason.as_deref()),
        usage: state.usage.into_usage(),
    }));

    Ok(())
}

fn map_stop_reason(reason: Option<&str>) -> StopReason {
    match reason {
        Some("end_turn") | None => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        Some(other) => StopReason::Other(other.to_string()),
    }
}

/// Classify an `error` event the API sent inside the stream. An overloaded
/// or rate-limited API can answer `200` and report the problem this way.
fn stream_error(data: &Value) -> ProviderError {
    let error = data.get("error");
    let code = error.and_then(|e| e.get("type")).and_then(Value::as_str);
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("unknown Anthropic error");
    ProviderError::from_stream_error(code, format!("Anthropic API error: {message}"))
}

impl AnthropicStream {
    /// Apply one server-sent event. Returns `true` on `message_stop`, the
    /// end of the response.
    fn handle(&mut self, event: &SseEvent, tx: &EventSender) -> Result<bool> {
        let Ok(data) = serde_json::from_str::<Value>(&event.data) else {
            return Ok(false);
        };
        // The payload repeats the event name in `type`. Fall back to it
        // when a proxy dropped the `event:` line.
        let kind = event
            .event
            .as_deref()
            .or_else(|| data.get("type").and_then(Value::as_str))
            .unwrap_or("");

        match kind {
            "message_start" => {
                if let Some(usage) = data.get("message").and_then(|m| m.get("usage")) {
                    self.usage.merge(usage);
                }
            }
            "content_block_start" => self.content_block_start(&data, tx),
            "content_block_delta" => self.content_block_delta(&data, tx),
            "content_block_stop" => self.content_block_stop(tx),
            "message_delta" => {
                if let Some(reason) = data
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop_reason = Some(reason.to_string());
                }
                if let Some(usage) = data.get("usage") {
                    self.usage.merge(usage);
                }
            }
            "message_stop" => {
                self.finished = true;
                return Ok(true);
            }
            "error" => return Err(stream_error(&data).into()),
            _ => {}
        }

        Ok(false)
    }

    fn content_block_start(&mut self, data: &Value, tx: &EventSender) {
        let block = match data.get("content_block") {
            Some(b) => b,
            None => return,
        };
        let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let field = |name: &str| {
            block
                .get(name)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };

        match block_type {
            "text" => {
                self.block = BlockState::Text;
            }
            "thinking" => {
                // The start event normally carries empty strings, but any
                // text it does carry is part of the block.
                let text = field("thinking");
                if !text.is_empty() {
                    let _ = tx.send(Ok(ProviderEvent::ThinkingDelta { text: text.clone() }));
                }
                self.block = BlockState::Thinking {
                    text,
                    signature: field("signature"),
                };
            }
            "redacted_thinking" => {
                // Arrives whole in the start event. Nothing to show; the
                // encrypted data goes back with the turn.
                let _ = tx.send(Ok(ProviderEvent::ThinkingDone {
                    text: String::new(),
                    signature: None,
                    replay: Some(ReasoningReplay::AnthropicRedacted {
                        data: field("data"),
                    }),
                }));
                self.block = BlockState::None;
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                self.block = BlockState::ToolUse { id: id.clone() };
                let _ = tx.send(Ok(ProviderEvent::ToolUseStart { id, name }));
            }
            _ => {}
        }
    }

    fn content_block_delta(&mut self, data: &Value, tx: &EventSender) {
        let delta = match data.get("delta") {
            Some(d) => d,
            None => return,
        };
        let delta_type = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");

        match delta_type {
            "text_delta" => {
                if let Some(text) = delta.get("text").and_then(|v| v.as_str())
                    && !text.is_empty()
                {
                    let _ = tx.send(Ok(ProviderEvent::TextDelta {
                        text: text.to_string(),
                    }));
                }
            }
            "thinking_delta" => {
                if let Some(text) = delta.get("thinking").and_then(|v| v.as_str())
                    && !text.is_empty()
                {
                    if let BlockState::Thinking {
                        text: collected, ..
                    } = &mut self.block
                    {
                        collected.push_str(text);
                    }
                    let _ = tx.send(Ok(ProviderEvent::ThinkingDelta {
                        text: text.to_string(),
                    }));
                }
            }
            "input_json_delta" => {
                if let BlockState::ToolUse { id } = &self.block
                    && let Some(partial) = delta.get("partial_json").and_then(|v| v.as_str())
                    && !partial.is_empty()
                {
                    let _ = tx.send(Ok(ProviderEvent::ToolUseDelta {
                        id: id.clone(),
                        partial_json: partial.to_string(),
                    }));
                }
            }
            "signature_delta" => {
                if let Some(fragment) = delta.get("signature").and_then(|v| v.as_str())
                    && let BlockState::Thinking { signature, .. } = &mut self.block
                {
                    signature.push_str(fragment);
                }
            }
            _ => {}
        }
    }

    fn content_block_stop(&mut self, tx: &EventSender) {
        match std::mem::take(&mut self.block) {
            BlockState::ToolUse { id } => {
                let _ = tx.send(Ok(ProviderEvent::ToolUseStop { id }));
            }
            BlockState::Thinking { text, signature } => {
                tracing::debug!(sig_len = signature.len(), "thinking block complete");
                let _ = tx.send(Ok(ProviderEvent::ThinkingDone {
                    text,
                    signature: (!signature.is_empty()).then_some(signature),
                    replay: None,
                }));
            }
            BlockState::Text | BlockState::None => {}
        }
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
            model: "claude-3-5-sonnet".to_string(),
            system: vec![SystemBlock {
                text: "Be concise.".to_string(),
                cache: false,
            }],
            messages: vec![
                ProviderMessage {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "What is 1+1?".to_string(),
                    }],
                },
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "2".to_string(),
                    }],
                },
                ProviderMessage {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "And 2+2?".to_string(),
                    }],
                },
            ],
            tools: vec![ToolDescriptor {
                name: "read_file".to_string(),
                description: "Reads a file from disk".to_string(),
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
            temperature: Some(0.3),
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        }
    }

    #[test]
    fn transform_maps_the_basic_request() {
        let req = make_request();
        let body = anthropic_transform(&req, "default", None);
        assert_eq!(body["model"], "claude-3-5-sonnet");

        let system = body["system"].as_array().unwrap();
        assert_eq!(system[0]["type"], "text");
        assert_eq!(system[0]["text"], "Be concise.");

        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[2]["role"], "user");

        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "read_file");
        assert!(tools[0].get("input_schema").is_some());
    }

    #[test]
    fn transform_falls_back_to_default_model() {
        let mut req = make_request();
        req.model = String::new();
        let body = anthropic_transform(&req, "default-model", None);
        assert_eq!(body["model"], "default-model");
    }

    #[test]
    fn transform_file_mention_serializes_inline_to_model() {
        let mut req = make_request();
        req.messages = vec![ProviderMessage {
            role: Role::User,
            content: vec![
                ContentBlock::FileMention {
                    path: "src/lib.rs".to_string(),
                    content: "pub fn answer() -> u32 { 42 }".to_string(),
                    line_count: 1,
                    truncated: false,
                    original_bytes: 29,
                },
                ContentBlock::Text {
                    text: "explain this".to_string(),
                },
            ],
        }];
        let body = anthropic_transform(&req, "default", None);
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        // FileMention serialized first, then the typed text.
        assert_eq!(blocks.len(), 2);
        let mention_text = blocks[0]["text"].as_str().unwrap();
        assert!(mention_text.contains("<file path=\"src/lib.rs\">"));
        assert!(mention_text.contains("pub fn answer() -> u32 { 42 }"));
        assert!(!mention_text.contains("truncated"));
        assert_eq!(blocks[1]["text"].as_str().unwrap(), "explain this");
    }

    #[test]
    fn transform_truncated_file_mention_includes_note() {
        let mut req = make_request();
        req.messages = vec![ProviderMessage {
            role: Role::User,
            content: vec![ContentBlock::FileMention {
                path: "big.log".to_string(),
                content: "head only".to_string(),
                line_count: 1,
                truncated: true,
                original_bytes: 500_000,
            }],
        }];
        let body = anthropic_transform(&req, "default", None);
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        let text = blocks[0]["text"].as_str().unwrap();
        assert!(text.contains("head only"));
        assert!(text.contains("truncated"));
        assert!(text.contains("read_file"));
        assert!(text.contains("500000"));
    }

    /// The Messages API rejects a request without `max_tokens`, so the
    /// driver must fill one in when the caller resolved no limit (an unknown
    /// model with no configured override).
    #[test]
    fn transform_max_tokens_is_never_omitted() {
        let mut req = make_request();
        req.max_tokens = None;
        let body = anthropic_transform(&req, "default", None);
        assert_eq!(
            body["max_tokens"].as_u64().unwrap(),
            u64::from(DEFAULT_MAX_OUTPUT_TOKENS)
        );

        req.max_tokens = Some(12_000);
        let body = anthropic_transform(&req, "default", None);
        assert_eq!(body["max_tokens"].as_u64().unwrap(), 12_000);
    }

    /// Regression: a parallel tool-call batch produces one assistant
    /// message with N tool_use blocks, followed by N separate Role::Tool
    /// transcript messages (one per result, as the agent loop records
    /// them). The transform must coalesce those into a SINGLE user
    /// message holding all N tool_result blocks — Anthropic rejects
    /// consecutive user-role messages, so emitting one per result breaks
    /// the run. Order and tool_use_id pairing must be preserved, and a
    /// single errored result must not drop its siblings.
    #[test]
    fn transform_coalesces_parallel_tool_results_into_one_user_message() {
        let req = ProviderRequest {
            model: "m".to_string(),
            messages: vec![
                ProviderMessage {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: "read three files".to_string(),
                    }],
                },
                // One assistant turn with three parallel tool_use blocks.
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::ToolUse {
                            id: "call-1".to_string(),
                            name: "read_file".to_string(),
                            input: serde_json::json!({"path": "a.txt"}),
                            preview: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call-2".to_string(),
                            name: "read_file".to_string(),
                            input: serde_json::json!({"path": "b.txt"}),
                            preview: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call-3".to_string(),
                            name: "read_file".to_string(),
                            input: serde_json::json!({"path": "c.txt"}),
                            preview: None,
                        },
                    ],
                },
                // Three separate Role::Tool messages, exactly as the
                // agent loop records them. The middle one errored.
                ProviderMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-1".to_string(),
                        output: "contents of a".to_string(),
                        is_error: false,
                        tool_name: Some("read_file".to_string()),
                        input: None,
                        display: None,
                        modified_by: Vec::new(),
                        cleared_at: None,
                        images: Vec::new(),
                    }],
                },
                ProviderMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-2".to_string(),
                        output: "no such file".to_string(),
                        is_error: true,
                        tool_name: Some("read_file".to_string()),
                        input: None,
                        display: None,
                        modified_by: Vec::new(),
                        cleared_at: None,
                        images: Vec::new(),
                    }],
                },
                ProviderMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "call-3".to_string(),
                        output: "contents of c".to_string(),
                        is_error: false,
                        tool_name: Some("read_file".to_string()),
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

        let body = anthropic_transform(&req, "m", None);
        let messages = body["messages"].as_array().unwrap();

        // Exactly three wire messages: user prompt, assistant batch,
        // one coalesced user message of tool_results.
        assert_eq!(
            messages.len(),
            3,
            "parallel results must collapse into a single user message, got: {messages:#?}"
        );
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[2]["role"], "user");

        // The assistant turn carries all three tool_use blocks.
        let asst_content = messages[1]["content"].as_array().unwrap();
        assert_eq!(asst_content.len(), 3);
        assert_eq!(asst_content[0]["type"], "tool_use");
        assert_eq!(asst_content[0]["name"], "read_file");
        assert_eq!(asst_content[0]["id"], "call-1");

        // The single trailing user message holds one tool_result per
        // tool_use_id, in the original order.
        let tr = messages[2]["content"].as_array().unwrap();
        assert_eq!(tr.len(), 3, "one tool_result per tool_use_id");
        assert!(tr.iter().all(|b| b["type"] == "tool_result"));
        assert_eq!(tr[0]["tool_use_id"], "call-1");
        assert_eq!(tr[1]["tool_use_id"], "call-2");
        assert_eq!(tr[2]["tool_use_id"], "call-3");

        // The errored sibling is flagged but does not drop the others.
        assert!(tr[0].get("is_error").is_none());
        assert_eq!(tr[1]["is_error"], true);
        assert!(tr[2].get("is_error").is_none());
    }

    /// A second assistant turn after the first batch must not absorb the
    /// earlier tool results: the flush happens on the assistant boundary,
    /// keeping the conversation alternating user/assistant/user/assistant.
    /// Regression: Anthropic rejects `temperature` while extended thinking
    /// is on. The body must omit it entirely, while a thinking-off request
    /// to the same model still forwards it.
    #[test]
    fn transform_omits_temperature_when_thinking_on() {
        let mut req = make_request();
        req.model = "claude-sonnet-4-5".to_string();
        req.max_tokens = Some(64_000);
        req.temperature = Some(0.7);
        req.reasoning_effort = ReasoningEffort::Low;
        let body = anthropic_transform(&req, "default", None);
        assert!(
            body.get("temperature").is_none(),
            "temperature must be omitted when thinking is on, got: {body}"
        );
        assert_eq!(body["thinking"]["type"], "enabled");

        req.reasoning_effort = ReasoningEffort::Off;
        let body = anthropic_transform(&req, "default", None);
        let temp = body["temperature"].as_f64().unwrap();
        assert!((temp - 0.7).abs() < 1e-6, "expected ~0.7, got {temp}");
        assert!(body.get("thinking").is_none());
    }

    /// Claude Opus 4.7 and later reject any non-default sampling value on
    /// every request, thinking or not. Catalog agents set `temperature`.
    #[test]
    fn transform_never_sends_temperature_to_models_without_sampling() {
        for model in [
            "claude-opus-5-5",
            "claude-opus-4-7",
            "claude-sonnet-5",
            "claude-fable-5-1",
        ] {
            let mut req = make_request();
            req.model = model.to_string();
            req.temperature = Some(0.0);
            req.reasoning_effort = ReasoningEffort::Off;
            let body = anthropic_transform(&req, "default", None);
            assert!(body.get("temperature").is_none(), "{model}: {body}");
        }
    }

    fn reasoning_body(model: &str, effort: ReasoningEffort, max_tokens: u32) -> Value {
        let mut req = make_request();
        req.model = model.to_string();
        req.max_tokens = Some(max_tokens);
        req.temperature = None;
        req.reasoning_effort = effort;
        anthropic_transform(&req, "default", None)
    }

    fn beta_for(model: &str, effort: ReasoningEffort, max_tokens: u32) -> Option<String> {
        let mut req = make_request();
        req.model = model.to_string();
        req.max_tokens = Some(max_tokens);
        req.reasoning_effort = effort;
        anthropic_beta(&req, "default", &anthropic_transform(&req, "default", None))
    }

    /// Request shape for every effort on each kind of model, per the
    /// per-model table in Anthropic's thinking documentation.
    #[test]
    fn reasoning_request_shape_per_model_and_effort() {
        use ReasoningEffort::*;
        let summarized = serde_json::json!({"type": "adaptive", "display": "summarized"});
        // (model, effort, thinking, output_config.effort)
        let cases: Vec<(&str, ReasoningEffort, Option<Value>, Option<&str>)> = vec![
            // Opus 5.5: thinking cannot be disabled, so off is the lowest effort.
            ("claude-opus-5-5", Off, None, Some("low")),
            (
                "claude-opus-5-5",
                Low,
                Some(summarized.clone()),
                Some("low"),
            ),
            (
                "claude-opus-5-5",
                Medium,
                Some(summarized.clone()),
                Some("medium"),
            ),
            (
                "claude-opus-5-5",
                High,
                Some(summarized.clone()),
                Some("high"),
            ),
            (
                "claude-opus-5-5",
                Xhigh,
                Some(summarized.clone()),
                Some("xhigh"),
            ),
            (
                "claude-opus-5-5",
                Max,
                Some(summarized.clone()),
                Some("max"),
            ),
            ("claude-fable-5-1", Off, None, Some("low")),
            (
                "claude-fable-5-1",
                High,
                Some(summarized.clone()),
                Some("high"),
            ),
            // Sonnet 5.5: off is `between_tools`, at the default effort.
            (
                "claude-sonnet-5-5",
                Off,
                Some(serde_json::json!({"type": "between_tools"})),
                None,
            ),
            (
                "claude-sonnet-5-5",
                Medium,
                Some(summarized.clone()),
                Some("medium"),
            ),
            // Opus 5, Opus 4.7/4.8, Sonnet 5: `disabled` turns thinking off.
            (
                "claude-opus-5",
                Off,
                Some(serde_json::json!({"type": "disabled"})),
                None,
            ),
            (
                "claude-opus-5",
                High,
                Some(summarized.clone()),
                Some("high"),
            ),
            (
                "claude-opus-4-8",
                Xhigh,
                Some(summarized.clone()),
                Some("xhigh"),
            ),
            (
                "claude-sonnet-5",
                Off,
                Some(serde_json::json!({"type": "disabled"})),
                None,
            ),
            // The 4.6 models have no `xhigh`; the nearest level is `high`.
            (
                "claude-opus-4-6",
                Xhigh,
                Some(summarized.clone()),
                Some("high"),
            ),
            (
                "claude-sonnet-4-6",
                Max,
                Some(summarized.clone()),
                Some("max"),
            ),
            (
                "claude-sonnet-4-6",
                Off,
                Some(serde_json::json!({"type": "disabled"})),
                None,
            ),
            // Extended-thinking-only models take a budget, no effort...
            (
                "claude-sonnet-4-5-20250929",
                Low,
                Some(serde_json::json!({"type": "enabled", "budget_tokens": 4096})),
                None,
            ),
            (
                "claude-haiku-4-5",
                Medium,
                Some(serde_json::json!({"type": "enabled", "budget_tokens": 16384})),
                None,
            ),
            ("claude-haiku-4-5", Off, None, None),
            // ...except Opus 4.5, which takes both, with effort up to `high`.
            (
                "claude-opus-4-5-20251101",
                Max,
                Some(serde_json::json!({"type": "enabled", "budget_tokens": 32000})),
                Some("high"),
            ),
            // No thinking before Claude 3.7.
            ("claude-3-5-haiku-latest", High, None, None),
        ];
        for (model, effort, thinking, output_effort) in cases {
            let body = reasoning_body(model, effort, 64_000);
            assert_eq!(
                body.get("thinking").cloned(),
                thinking,
                "{model} at {effort}: thinking"
            );
            assert_eq!(
                body.get("output_config")
                    .and_then(|c| c.get("effort"))
                    .and_then(Value::as_str),
                output_effort,
                "{model} at {effort}: effort"
            );
        }
    }

    /// Platform ids name the same models.
    #[test]
    fn model_ids_in_platform_forms_are_recognised() {
        let opus45 = ModelThinking::of("claude-opus-4-5-20251101");
        assert_eq!(
            ModelThinking::of("us.anthropic.claude-opus-4-5-20251101-v1:0"),
            opus45
        );
        assert_eq!(ModelThinking::of("claude-opus-4-5@20251101"), opus45);
        assert_eq!(
            ModelThinking::of("claude-3-7-sonnet-20250219").style,
            ThinkingStyle::Budget {
                effort: false,
                interleaved: false
            }
        );
        assert_eq!(
            ModelThinking::of("claude-mythos-preview").style,
            ThinkingStyle::AlwaysOn
        );
        // A model the table does not know is assumed to be a new one.
        assert_eq!(
            ModelThinking::of("claude-opus-6").style,
            ThinkingStyle::AlwaysOn
        );
        assert_eq!(
            ModelThinking::of("some-proxy-alias").style,
            ThinkingStyle::AlwaysOn
        );
    }

    /// `budget_tokens` must stay below `max_tokens` and leave room for the
    /// reply. A limit too small for the minimum budget turns thinking off.
    #[test]
    fn thinking_budget_fits_under_max_tokens() {
        let body = reasoning_body("claude-sonnet-4-5", ReasoningEffort::High, 8192);
        assert_eq!(body["thinking"]["budget_tokens"], 4096);
        assert!(body["thinking"]["budget_tokens"].as_u64().unwrap() < 8192);

        let body = reasoning_body("claude-sonnet-4-5", ReasoningEffort::High, 2000);
        assert!(body.get("thinking").is_none(), "{body}");
        assert_eq!(
            beta_for("claude-sonnet-4-5", ReasoningEffort::High, 2000),
            None
        );
    }

    /// Models with only extended thinking need the interleaved-thinking
    /// beta to think between tool calls. Adaptive thinking does not, and
    /// Haiku 4.5 does not support interleaving.
    #[test]
    fn interleaved_thinking_beta_only_for_budget_models() {
        use ReasoningEffort::*;
        assert_eq!(
            beta_for("claude-sonnet-4-5", Medium, 64_000),
            Some("interleaved-thinking-2025-05-14".to_string())
        );
        assert_eq!(
            beta_for("claude-opus-4-1", Low, 64_000),
            Some("interleaved-thinking-2025-05-14".to_string())
        );
        assert_eq!(beta_for("claude-sonnet-4-5", Off, 64_000), None);
        assert_eq!(beta_for("claude-haiku-4-5", High, 64_000), None);
        assert_eq!(beta_for("claude-opus-5-5", High, 64_000), None);
        assert_eq!(beta_for("claude-sonnet-4-6", High, 64_000), None);
    }

    #[test]
    fn transform_flushes_tool_results_before_next_assistant_turn() {
        let req = ProviderRequest {
            model: "m".to_string(),
            messages: vec![
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: "c1".to_string(),
                        name: "read_file".to_string(),
                        input: serde_json::json!({"path": "a"}),
                        preview: None,
                    }],
                },
                ProviderMessage {
                    role: Role::Tool,
                    content: vec![ContentBlock::ToolResult {
                        tool_use_id: "c1".to_string(),
                        output: "a-contents".to_string(),
                        is_error: false,
                        tool_name: Some("read_file".to_string()),
                        input: None,
                        display: None,
                        modified_by: Vec::new(),
                        cleared_at: None,
                        images: Vec::new(),
                    }],
                },
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "done".to_string(),
                    }],
                },
            ],
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        };

        let body = anthropic_transform(&req, "m", None);
        let messages = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["assistant", "user", "assistant"]);
    }

    // ---- prompt caching -------------------------------------------------

    fn text_message(role: Role, text: &str) -> ProviderMessage {
        ProviderMessage {
            role,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    fn tool_use_message(id: &str) -> ProviderMessage {
        ProviderMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: format!("calling {id}"),
                },
                ContentBlock::ToolUse {
                    id: id.to_string(),
                    name: "read_file".to_string(),
                    input: serde_json::json!({"path": format!("{id}.txt")}),
                    preview: None,
                },
            ],
        }
    }

    fn tool_result_message(id: &str) -> ProviderMessage {
        ProviderMessage {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: id.to_string(),
                output: format!("contents of {id}"),
                is_error: false,
                tool_name: Some("read_file".to_string()),
                input: None,
                display: None,
                modified_by: Vec::new(),
                cleared_at: None,
                images: Vec::new(),
            }],
        }
    }

    fn tool(name: &str) -> ToolDescriptor {
        ToolDescriptor {
            name: name.to_string(),
            description: format!("the {name} tool"),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            category: ToolCategory::Read,
            permission: rb_schema::tool::ToolPermissionSpec {
                category: ToolCategory::Read,
                params: vec![],
            },
            concurrency: Concurrency::Exclusive,
        }
    }

    /// A request shaped like the middle of a tool loop: a cached system
    /// prompt, two tools, and a transcript that ends in tool results.
    fn tool_loop_request() -> ProviderRequest {
        ProviderRequest {
            model: "claude-sonnet-4-5".to_string(),
            system: vec![
                SystemBlock {
                    text: "You are a coding agent.".to_string(),
                    cache: true,
                },
                SystemBlock {
                    text: "Project instructions.".to_string(),
                    cache: true,
                },
            ],
            messages: vec![
                text_message(Role::User, "read both files"),
                ProviderMessage {
                    role: Role::Assistant,
                    content: vec![
                        ContentBlock::ToolUse {
                            id: "call-a".to_string(),
                            name: "read_file".to_string(),
                            input: serde_json::json!({"path": "a.txt"}),
                            preview: None,
                        },
                        ContentBlock::ToolUse {
                            id: "call-b".to_string(),
                            name: "read_file".to_string(),
                            input: serde_json::json!({"path": "b.txt"}),
                            preview: None,
                        },
                    ],
                },
                tool_result_message("call-a"),
                tool_result_message("call-b"),
            ],
            tools: vec![tool("edit_file"), tool("read_file")],
            max_tokens: Some(1024),
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        }
    }

    /// JSON pointers of every block that carries `cache_control`, in render
    /// order (tools, system, messages).
    fn breakpoints(body: &Value) -> Vec<String> {
        let mut found = Vec::new();
        let marked = |v: &Value| v.get("cache_control").is_some();
        for (i, tool) in body["tools"].as_array().into_iter().flatten().enumerate() {
            if marked(tool) {
                found.push(format!("/tools/{i}"));
            }
        }
        for (i, block) in body["system"].as_array().into_iter().flatten().enumerate() {
            if marked(block) {
                found.push(format!("/system/{i}"));
            }
        }
        for (m, message) in body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            for (b, block) in message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if marked(block) {
                    found.push(format!("/messages/{m}/content/{b}"));
                }
            }
        }
        found
    }

    /// The request with every `cache_control` removed: the bytes the cache
    /// actually matches on.
    fn without_breakpoints(mut body: Value) -> Value {
        fn strip(value: &mut Value) {
            match value {
                Value::Object(map) => {
                    map.remove("cache_control");
                    map.values_mut().for_each(strip);
                }
                Value::Array(items) => items.iter_mut().for_each(strip),
                _ => {}
            }
        }
        strip(&mut body);
        body
    }

    /// Regression: the breakpoint used to go on the last *user text* block
    /// only, so in a tool loop (where the transcript ends in tool results)
    /// nothing after the typed message was ever cached.
    #[test]
    fn cache_breakpoints_cover_tools_system_and_the_tool_result_tail() {
        let body = anthropic_transform(&tool_loop_request(), "default", None);
        assert_eq!(
            breakpoints(&body),
            vec![
                // The last tool definition: caches the whole tool list.
                "/tools/1",
                // The stable system prefix.
                "/system/0",
                "/system/1",
                // The last block of the final message: the second
                // tool_result of the coalesced user message.
                "/messages/2/content/1",
            ]
        );
        let tail = &body["messages"][2]["content"][1];
        assert_eq!(tail["type"], "tool_result");
        assert_eq!(tail["tool_use_id"], "call-b");
        assert_eq!(
            tail["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["tools"][1]["cache_control"],
            serde_json::json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn cache_breakpoint_lands_on_the_final_block_whatever_its_role_or_type() {
        // Final message is typed user text.
        let mut req = tool_loop_request();
        req.messages.push(text_message(Role::Assistant, "done"));
        req.messages
            .push(text_message(Role::User, "thanks, now edit a.txt"));
        let body = anthropic_transform(&req, "default", None);
        assert_eq!(breakpoints(&body).last().unwrap(), "/messages/4/content/0");
        assert_eq!(body["messages"][4]["content"][0]["type"], "text");

        // Final message is an assistant turn ending in a tool_use.
        let mut req = tool_loop_request();
        req.messages.push(tool_use_message("call-c"));
        let body = anthropic_transform(&req, "default", None);
        assert_eq!(breakpoints(&body).last().unwrap(), "/messages/3/content/1");
        assert_eq!(body["messages"][3]["role"], "assistant");
        assert_eq!(body["messages"][3]["content"][1]["type"], "tool_use");

        // Final block is a file mention rendered as text, after typed text.
        let mut req = tool_loop_request();
        req.messages.push(text_message(Role::Assistant, "done"));
        req.messages.push(ProviderMessage {
            role: Role::User,
            content: vec![
                ContentBlock::Text {
                    text: "look at this".to_string(),
                },
                ContentBlock::FileMention {
                    path: "src/lib.rs".to_string(),
                    content: "fn main() {}".to_string(),
                    line_count: 1,
                    truncated: false,
                    original_bytes: 12,
                },
            ],
        });
        let body = anthropic_transform(&req, "default", None);
        assert_eq!(breakpoints(&body).last().unwrap(), "/messages/4/content/1");
    }

    /// Only one conversation breakpoint exists, and it moves with the tail:
    /// earlier messages carry none.
    #[test]
    fn only_the_final_message_carries_a_conversation_breakpoint() {
        let mut req = tool_loop_request();
        req.messages.push(text_message(Role::Assistant, "done"));
        req.messages.push(text_message(Role::User, "next"));
        let body = anthropic_transform(&req, "default", None);
        let in_messages: Vec<String> = breakpoints(&body)
            .into_iter()
            .filter(|p| p.starts_with("/messages/"))
            .collect();
        assert_eq!(in_messages, vec!["/messages/4/content/0"]);
    }

    #[test]
    fn cache_breakpoints_never_exceed_the_api_limit() {
        let mut req = tool_loop_request();
        // Five flagged system blocks would need five breakpoints on their
        // own. The API allows four per request in total.
        req.system = (0..5)
            .map(|i| SystemBlock {
                text: format!("stable block {i}"),
                cache: true,
            })
            .collect();
        let body = anthropic_transform(&req, "default", None);
        let found = breakpoints(&body);
        assert_eq!(found.len(), MAX_CACHE_BREAKPOINTS);
        // The conversation tail and the tools keep theirs. The system
        // prompt gets the rest, on its last flagged blocks.
        assert_eq!(
            found,
            vec![
                "/tools/1",
                "/system/3",
                "/system/4",
                "/messages/2/content/1"
            ]
        );
    }

    #[test]
    fn system_breakpoint_goes_on_the_last_stable_block_not_a_volatile_one() {
        let mut req = tool_loop_request();
        req.system = vec![
            SystemBlock {
                text: "stable instructions".to_string(),
                cache: true,
            },
            SystemBlock {
                text: "volatile status".to_string(),
                cache: false,
            },
        ];
        let body = anthropic_transform(&req, "default", None);
        assert!(body["system"][0].get("cache_control").is_some());
        assert!(
            body["system"][1].get("cache_control").is_none(),
            "a block that changes between requests must not end a cached prefix"
        );
    }

    #[test]
    fn no_stable_system_prefix_means_no_breakpoints_at_all() {
        let mut req = tool_loop_request();
        for block in &mut req.system {
            block.cache = false;
        }
        let body = anthropic_transform(&req, "default", None);
        assert!(
            breakpoints(&body).is_empty(),
            "got {:?}",
            breakpoints(&body)
        );

        req.system.clear();
        let body = anthropic_transform(&req, "default", None);
        assert!(breakpoints(&body).is_empty());
        assert!(body.get("system").is_none());
    }

    #[test]
    fn conversation_breakpoint_skips_thinking_blocks() {
        let mut req = tool_loop_request();
        req.messages.push(ProviderMessage {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "answer".to_string(),
                },
                ContentBlock::Thinking {
                    text: "afterthought".to_string(),
                    signature: Some("sig".to_string()),
                    replay: None,
                },
            ],
        });
        let body = anthropic_transform(&req, "default", None);
        let last = &body["messages"][3]["content"];
        assert_eq!(last[1]["type"], "thinking");
        assert!(
            last[1].get("cache_control").is_none(),
            "thinking blocks cannot carry cache_control"
        );
        assert!(last[0].get("cache_control").is_some());
    }

    /// The property prompt caching depends on: apart from the moving
    /// breakpoint, each request must repeat the previous one byte for byte
    /// and only append. Walks a tool loop turn by turn and checks that every
    /// request's conversation is a strict extension of the one before.
    #[test]
    fn each_request_extends_the_previous_one_unchanged() {
        let transcript = vec![
            text_message(Role::User, "read the files"),
            tool_use_message("call-1"),
            tool_result_message("call-1"),
            tool_use_message("call-2"),
            tool_result_message("call-2"),
            text_message(Role::Assistant, "both read"),
            text_message(Role::User, "now a third"),
            tool_use_message("call-3"),
            tool_result_message("call-3"),
        ];
        // A request goes out whenever the transcript ends in user content.
        let request_points: Vec<usize> = transcript
            .iter()
            .enumerate()
            .filter(|(_, m)| matches!(m.role, Role::User | Role::Tool))
            .map(|(i, _)| i + 1)
            .collect();
        assert_eq!(request_points.len(), 5);

        let mut previous: Option<Value> = None;
        for end in request_points {
            let mut req = tool_loop_request();
            req.messages = transcript[..end].to_vec();
            let body = anthropic_transform(&req, "default", None);
            assert!(breakpoints(&body).len() <= MAX_CACHE_BREAKPOINTS);
            let body = without_breakpoints(body);

            if let Some(previous) = &previous {
                assert_eq!(previous["tools"], body["tools"], "tools must not change");
                assert_eq!(previous["system"], body["system"], "system must not change");
                let before = previous["messages"].as_array().unwrap();
                let after = body["messages"].as_array().unwrap();
                assert!(after.len() > before.len(), "a request must only append");
                assert_eq!(
                    &after[..before.len()],
                    before.as_slice(),
                    "the earlier conversation must reappear unchanged"
                );
            }
            previous = Some(body);
        }
    }

    // ---- transcript shapes ------------------------------------------------

    /// A turn that failed or was cancelled before any reply leaves two user
    /// messages in a row. The API wants alternating roles, so they are sent
    /// as one user turn.
    #[test]
    fn consecutive_user_messages_are_sent_as_one_turn() {
        let mut req = make_request();
        req.messages = vec![
            text_message(Role::User, "first try"),
            text_message(Role::User, "second try"),
        ];
        let body = anthropic_transform(&req, "default", None);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["role"], "user");
        let content = messages[0]["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "first try");
        assert_eq!(content[1]["text"], "second try");
    }

    /// Tool results followed by typed text (a cancelled batch, then the
    /// user's next message) share one user turn, results first: the API
    /// rejects a tool_result that does not open the message after its
    /// tool_use.
    #[test]
    fn user_text_after_tool_results_joins_them_in_one_turn() {
        let mut req = tool_loop_request();
        req.messages
            .push(text_message(Role::User, "never mind, stop"));
        let body = anthropic_transform(&req, "default", None);
        let messages = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["user", "assistant", "user"]);
        let last = messages[2]["content"].as_array().unwrap();
        assert_eq!(last[0]["type"], "tool_result");
        assert_eq!(last[1]["type"], "tool_result");
        assert_eq!(last[2]["type"], "text");
        assert_eq!(last[2]["text"], "never mind, stop");
    }

    /// Reasoning recorded without a signature (another provider's, or a
    /// reply cut off mid-thought) must not be sent: the API rejects a
    /// thinking block that lacks one.
    #[test]
    fn thinking_without_a_signature_is_not_sent() {
        let mut req = make_request();
        req.messages = vec![
            text_message(Role::User, "hi"),
            ProviderMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        text: "unsigned reasoning".to_string(),
                        signature: None,
                        replay: None,
                    },
                    ContentBlock::Thinking {
                        text: "codex summary".to_string(),
                        signature: None,
                        replay: Some(ReasoningReplay::OpenaiReasoning {
                            id: Some("rs_1".to_string()),
                            summary: vec!["codex summary".to_string()],
                            encrypted_content: Some("enc".to_string()),
                        }),
                    },
                    ContentBlock::Thinking {
                        text: "signed reasoning".to_string(),
                        signature: Some("sig-1".to_string()),
                        replay: None,
                    },
                    ContentBlock::Text {
                        text: "hello".to_string(),
                    },
                ],
            },
            text_message(Role::User, "again"),
        ];
        let body = anthropic_transform(&req, "default", None);
        let content = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["thinking"], "signed reasoning");
        assert_eq!(content[0]["signature"], "sig-1");
        assert_eq!(content[1]["type"], "text");
    }

    /// Thinking goes back unchanged, in order: an empty `thinking` field
    /// (display omitted) still carries its signature, and redacted thinking
    /// goes back as `redacted_thinking` with its data.
    #[test]
    fn signed_and_redacted_thinking_go_back_unchanged() {
        let mut req = make_request();
        req.messages = vec![
            text_message(Role::User, "hi"),
            ProviderMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        text: String::new(),
                        signature: Some("EosnCkYICxIMMb3LzNrMu".to_string()),
                        replay: None,
                    },
                    ContentBlock::Thinking {
                        text: String::new(),
                        signature: None,
                        replay: Some(ReasoningReplay::AnthropicRedacted {
                            data: "EmwKAhgBEgy3va3pzix".to_string(),
                        }),
                    },
                    ContentBlock::ToolUse {
                        id: "toolu_1".to_string(),
                        name: "read_file".to_string(),
                        input: serde_json::json!({"path": "a"}),
                        preview: None,
                    },
                ],
            },
            tool_result_message("toolu_1"),
        ];
        let body = anthropic_transform(&req, "default", None);
        let content = &body["messages"][1]["content"];
        assert_eq!(
            content[0],
            serde_json::json!({"type": "thinking", "thinking": "", "signature": "EosnCkYICxIMMb3LzNrMu"})
        );
        assert_eq!(
            content[1],
            serde_json::json!({"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"})
        );
        assert_eq!(content[2]["type"], "tool_use");
    }

    #[test]
    fn empty_system_blocks_are_not_sent() {
        let mut req = make_request();
        req.system = vec![
            SystemBlock {
                text: String::new(),
                cache: true,
            },
            SystemBlock {
                text: "real".to_string(),
                cache: true,
            },
        ];
        let body = anthropic_transform(&req, "default", None);
        let system = body["system"].as_array().unwrap();
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["text"], "real");
        assert!(system[0].get("cache_control").is_some());
    }

    // ---- stream parsing ---------------------------------------------------

    use crate::error::ProviderErrorKind;
    use crate::sse::test_support::{
        broken_response, chunked_response, every_two_way_split, stalled_response,
    };

    fn sse(event: &str, data: Value) -> String {
        format!("event: {event}\ndata: {data}\n\n")
    }

    /// A complete Messages API stream for a reply that says `text`.
    fn text_reply_stream(text: &str) -> String {
        [
            sse(
                "message_start",
                serde_json::json!({"type": "message_start", "message": {
                    "id": "msg_1", "type": "message", "role": "assistant", "content": [],
                    "usage": {
                        "input_tokens": 12,
                        "cache_creation_input_tokens": 300,
                        "cache_read_input_tokens": 9000,
                        "output_tokens": 1
                    }
                }}),
            ),
            sse(
                "content_block_start",
                serde_json::json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "text", "text": ""}}),
            ),
            sse("ping", serde_json::json!({"type": "ping"})),
            sse(
                "content_block_delta",
                serde_json::json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "text_delta", "text": text}}),
            ),
            sse(
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ),
            sse(
                "message_delta",
                serde_json::json!({"type": "message_delta",
                    "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                    "usage": {"output_tokens": 57}}),
            ),
            sse("message_stop", serde_json::json!({"type": "message_stop"})),
        ]
        .concat()
    }

    /// Run the stream parser over `response` and collect what it emitted.
    async fn parse(
        response: reqwest::Response,
        idle_timeout: Option<Duration>,
    ) -> (Vec<ProviderEvent>, Option<anyhow::Error>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let result = parse_anthropic_sse(response, &tx, idle_timeout).await;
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

    fn usage_of(events: &[ProviderEvent]) -> Usage {
        events
            .iter()
            .find_map(|e| match e {
                ProviderEvent::MessageStop { usage, .. } => usage.clone(),
                _ => None,
            })
            .expect("a MessageStop with usage")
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

    #[tokio::test]
    async fn stream_with_crlf_line_endings_is_parsed() {
        let body = text_reply_stream("hello").replace('\n', "\r\n");
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none(), "unexpected error: {error:?}");
        assert_eq!(text_of(&events), "hello");
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                ..
            })
        ));
    }

    /// Regression for the context meter: Anthropic's `input_tokens` leaves
    /// out the tokens read from and written to the cache, so reporting it
    /// alone undercounted the prompt by nearly all of it.
    #[tokio::test]
    async fn usage_counts_the_whole_prompt_including_cached_tokens() {
        let body = text_reply_stream("hi");
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        let usage = usage_of(&events);
        assert_eq!(usage.input_tokens, 12 + 300 + 9000);
        assert_eq!(usage.cache_creation_tokens, Some(300));
        assert_eq!(usage.cache_read_tokens, Some(9000));
        // The final count from `message_delta`, not start + delta.
        assert_eq!(usage.output_tokens, 57);
        assert_eq!(usage.context_tokens(), 12 + 300 + 9000 + 57);
    }

    /// `message_delta` usage is cumulative and may repeat the prompt
    /// counts. Regression: the two usage objects used to be added together,
    /// which doubled the prompt whenever the delta carried it.
    #[tokio::test]
    async fn cumulative_usage_in_message_delta_is_not_added_twice() {
        let body = text_reply_stream("hi").replace(
            r#""usage":{"output_tokens":57}"#,
            r#""usage":{"input_tokens":12,"cache_creation_input_tokens":300,"cache_read_input_tokens":9000,"output_tokens":57}"#,
        );
        assert!(body.contains(r#""cache_read_input_tokens":9000,"output_tokens":57"#));
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        let usage = usage_of(&events);
        assert_eq!(usage.input_tokens, 12 + 300 + 9000);
        assert_eq!(usage.cache_read_tokens, Some(9000));
        assert_eq!(usage.output_tokens, 57);
        assert_eq!(usage.reasoning_tokens, None);
    }

    /// A stream with a summarized thinking block, a redacted one, and a
    /// tool call, shaped like the trace in Anthropic's streaming thinking
    /// documentation.
    fn thinking_tool_stream() -> String {
        let start = |index: u64, block: Value| {
            sse(
                "content_block_start",
                serde_json::json!({"type": "content_block_start", "index": index,
                    "content_block": block}),
            )
        };
        let delta = |index: u64, delta: Value| {
            sse(
                "content_block_delta",
                serde_json::json!({"type": "content_block_delta", "index": index,
                    "delta": delta}),
            )
        };
        let stop = |index: u64| {
            sse(
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": index}),
            )
        };
        [
            sse(
                "message_start",
                serde_json::json!({"type": "message_start", "message": {
                    "id": "msg_1", "type": "message", "role": "assistant", "content": [],
                    "usage": {"input_tokens": 10, "output_tokens": 1}
                }}),
            ),
            start(0, serde_json::json!({"type": "thinking", "thinking": "", "signature": ""})),
            delta(
                0,
                serde_json::json!({"type": "thinking_delta", "thinking": "I need the file.\n"}),
            ),
            delta(
                0,
                serde_json::json!({"type": "thinking_delta", "thinking": "Reading it — ünïcode ✓"}),
            ),
            delta(
                0,
                serde_json::json!({"type": "signature_delta", "signature": "EqQBCgIYAhIM1gbcDa9GJwZA2b"}),
            ),
            stop(0),
            start(
                1,
                serde_json::json!({"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix/LafPsn4a"}),
            ),
            stop(1),
            start(
                2,
                serde_json::json!({"type": "tool_use", "id": "toolu_01", "name": "read_file", "input": {}}),
            ),
            delta(
                2,
                serde_json::json!({"type": "input_json_delta", "partial_json": "{\"path\": \"a.rs\"}"}),
            ),
            stop(2),
            sse(
                "message_delta",
                serde_json::json!({"type": "message_delta",
                    "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                    "usage": {"output_tokens": 90, "output_tokens_details": {"thinking_tokens": 60}}}),
            ),
            sse("message_stop", serde_json::json!({"type": "message_stop"})),
        ]
        .concat()
    }

    #[tokio::test]
    async fn thinking_deltas_stream_and_blocks_carry_their_signature() {
        let (events, error) = parse(
            chunked_response(vec![thinking_tool_stream().into_bytes()]),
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
        assert_eq!(streamed, "I need the file.\nReading it — ünïcode ✓");
        let done: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ThinkingDone {
                    text,
                    signature,
                    replay,
                } => Some((text.clone(), signature.clone(), replay.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            done,
            vec![
                (
                    "I need the file.\nReading it — ünïcode ✓".to_string(),
                    Some("EqQBCgIYAhIM1gbcDa9GJwZA2b".to_string()),
                    None,
                ),
                (
                    String::new(),
                    None,
                    Some(ReasoningReplay::AnthropicRedacted {
                        data: "EmwKAhgBEgy3va3pzix/LafPsn4a".to_string()
                    }),
                ),
            ]
        );
        // Both thinking blocks complete before the tool call starts.
        let order: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ThinkingDone { .. } => Some("thinking"),
                ProviderEvent::ToolUseStart { .. } => Some("tool"),
                _ => None,
            })
            .collect();
        assert_eq!(order, vec!["thinking", "thinking", "tool"]);
        assert_eq!(usage_of(&events).reasoning_tokens, Some(60));
    }

    /// With `display: omitted` a block streams one empty delta and its
    /// signature. The block must still be handed over: it goes back with
    /// the turn.
    #[tokio::test]
    async fn omitted_thinking_block_is_still_reported() {
        let body = thinking_tool_stream()
            .replace("I need the file.\\n", "")
            .replace("Reading it — ünïcode ✓", "");
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none(), "{error:?}");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ProviderEvent::ThinkingDelta { .. })),
            "empty deltas are not passed on"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderEvent::ThinkingDone { text, signature: Some(sig), .. }
                if text.is_empty() && sig == "EqQBCgIYAhIM1gbcDa9GJwZA2b"
        )));
    }

    #[tokio::test]
    async fn thinking_tokens_are_reported_as_reasoning_tokens() {
        let body = text_reply_stream("hi").replace(
            r#""usage":{"output_tokens":57}"#,
            r#""usage":{"output_tokens":57,"output_tokens_details":{"thinking_tokens":40}}"#,
        );
        assert!(body.contains("thinking_tokens"));
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        let usage = usage_of(&events);
        assert_eq!(usage.output_tokens, 57);
        assert_eq!(usage.reasoning_tokens, Some(40));
    }

    /// Regression: a body that ended early used to be reported as a finished
    /// `end_turn` reply, hiding a dropped connection behind a short answer.
    #[tokio::test]
    async fn stream_that_ends_before_message_stop_is_an_error() {
        let full = text_reply_stream("partial answer");
        let cut = full.find("event: content_block_stop").unwrap();
        let (events, error) = parse(
            chunked_response(vec![full.as_bytes()[..cut].to_vec()]),
            None,
        )
        .await;
        assert_eq!(text_of(&events), "partial answer");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ProviderEvent::MessageStop { .. })),
            "a cut-off stream must not look finished"
        );
        let error = error.expect("early end of stream is an error");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Connection);
        assert!(
            typed
                .message
                .contains("ended before the response was complete")
        );
    }

    #[tokio::test]
    async fn connection_reset_mid_stream_is_a_connection_error() {
        let full = text_reply_stream("partial answer");
        let cut = full.find("event: content_block_stop").unwrap();
        let (events, error) =
            parse(broken_response(vec![full.as_bytes()[..cut].to_vec()]), None).await;
        assert_eq!(text_of(&events), "partial answer");
        let error = error.expect("a reset is an error");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Connection);
        assert!(typed.message.starts_with("connection to Anthropic failed"));
    }

    /// An overloaded API can answer `200` and then report the overload as
    /// an `error` event. It must be classified as transient so the request
    /// is retried.
    #[tokio::test]
    async fn overloaded_error_event_is_classified_as_transient() {
        let body = sse(
            "error",
            serde_json::json!({"type": "error",
                "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        );
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(!events.iter().any(ProviderEvent::is_content));
        let error = error.expect("error event surfaces");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::Overloaded);
        assert!(typed.kind.is_transient());
        assert_eq!(typed.message, "Anthropic API error: Overloaded");

        let body = sse(
            "error",
            serde_json::json!({"type": "error",
                "error": {"type": "invalid_request_error", "message": "bad"}}),
        );
        let (_, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        let error = error.expect("error event surfaces");
        assert_eq!(
            error.downcast_ref::<ProviderError>().unwrap().kind,
            ProviderErrorKind::Fatal
        );
    }

    #[tokio::test]
    async fn silent_stream_ends_with_an_idle_timeout_error() {
        let full = text_reply_stream("partial answer");
        let cut = full.find("event: content_block_stop").unwrap();
        let (events, error) = parse(
            stalled_response(vec![full.as_bytes()[..cut].to_vec()]),
            Some(Duration::from_millis(50)),
        )
        .await;
        assert_eq!(text_of(&events), "partial answer");
        let error = error.expect("a stalled stream must time out");
        let typed = error.downcast_ref::<ProviderError>().unwrap();
        assert_eq!(typed.kind, ProviderErrorKind::IdleTimeout);
        assert!(
            typed
                .message
                .starts_with("no data from Anthropic for 0.05s")
        );
    }

    /// The parser stops at `message_stop` instead of waiting for the server
    /// to close the connection.
    #[tokio::test]
    async fn parser_finishes_at_message_stop_without_waiting_for_eof() {
        let body = text_reply_stream("done");
        let (events, error) = tokio::time::timeout(
            Duration::from_secs(5),
            parse(stalled_response(vec![body.into_bytes()]), None),
        )
        .await
        .expect("the parser must not wait for a connection that stays open");
        assert!(error.is_none());
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop { .. })
        ));
    }

    #[tokio::test]
    async fn tool_use_stream_emits_start_deltas_and_stop() {
        let body = [
            sse(
                "message_start",
                serde_json::json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}}),
            ),
            sse(
                "content_block_start",
                serde_json::json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {}}}),
            ),
            sse(
                "content_block_delta",
                serde_json::json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}}),
            ),
            sse(
                "content_block_delta",
                serde_json::json!({"type": "content_block_delta", "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": "\"é.txt\"}"}}),
            ),
            sse(
                "content_block_stop",
                serde_json::json!({"type": "content_block_stop", "index": 0}),
            ),
            sse(
                "message_delta",
                serde_json::json!({"type": "message_delta",
                    "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
            ),
            sse("message_stop", serde_json::json!({"type": "message_stop"})),
        ]
        .concat();
        let (events, error) = parse(chunked_response(vec![body.into_bytes()]), None).await;
        assert!(error.is_none());
        let args: String = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ToolUseDelta { partial_json, .. } => Some(partial_json.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(args, "{\"path\":\"é.txt\"}");
        assert!(events.iter().any(
            |e| matches!(e, ProviderEvent::ToolUseStart { id, name } if id == "toolu_1" && name == "read_file")
        ));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::ToolUseStop { id } if id == "toolu_1"))
        );
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                ..
            })
        ));
    }

    #[test]
    fn the_messages_endpoint_follows_the_base_url() {
        for (base, endpoint) in [
            (DEFAULT_BASE_URL, "https://api.anthropic.com/v1/messages"),
            ("https://gw.example/", "https://gw.example/v1/messages"),
            ("https://gw.example/v1", "https://gw.example/v1/messages"),
            ("https://gw.example/v1/", "https://gw.example/v1/messages"),
            (
                "http://127.0.0.1:9/anthropic",
                "http://127.0.0.1:9/anthropic/v1/messages",
            ),
            (
                "https://gw.example/v1/messages",
                "https://gw.example/v1/messages",
            ),
        ] {
            assert_eq!(messages_endpoint(base), endpoint, "{base}");
        }
    }

    /// The requested schema rides `output_config.format` — no name, no
    /// strictness flag — and does not disturb an `effort` already there.
    #[test]
    fn a_requested_response_format_rides_output_config() {
        let mut req = make_request();
        req.model = "claude-opus-5-5".to_string();
        req.reasoning_effort = ReasoningEffort::High;
        req.response_format = Some(JsonSchemaFormat {
            name: "review_verdict".to_string(),
            schema: serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["decision", "reason"],
                "properties": {
                    "decision": {"type": "string", "enum": ["allow", "deny", "defer"]},
                    "reason": {"type": "string", "maxLength": 300},
                },
            }),
            strict: true,
        });
        let body = anthropic_transform(&req, "default", req.response_format.as_ref());
        let config = &body["output_config"];
        assert_eq!(config["effort"], "high", "effort stays beside the format");
        assert_eq!(
            config["format"],
            serde_json::json!({
                "type": "json_schema",
                "schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["decision", "reason"],
                    "properties": {
                        "decision": {"type": "string", "enum": ["allow", "deny", "defer"]},
                        "reason": {"type": "string"},
                    },
                },
            })
        );
        // The request's own schema is not the one the wire mangled.
        assert!(
            req.response_format.as_ref().unwrap().schema["properties"]["reason"]
                .get("maxLength")
                .is_some()
        );

        // Without a request format, `output_config` keeps whatever the
        // reasoning settings put in it and grows no `format`.
        let plain = anthropic_transform(&req, "default", None);
        assert!(plain["output_config"].get("format").is_none());
    }

    /// The structured-output parameter goes to Anthropic's own endpoint
    /// alone: third-party Anthropic-compatible endpoints (z.ai's
    /// `/api/anthropic`, gateways) may not take it.
    #[tokio::test]
    async fn a_third_party_endpoint_never_sees_the_response_format() {
        use rb_testing::wire::{Script, Wire, WireServer};

        let server = WireServer::start(Script::new().text("hi")).await;
        let provider = AnthropicProvider::new(
            Some(&server.base_url(Wire::AnthropicMessages)),
            "claude-opus-5-5",
            Arc::new(crate::credential::StaticKey::new("token")),
            BTreeMap::new(),
            &crate::kinds::HttpOptions::default(),
        );
        assert_eq!(
            provider.response_format_support("claude-opus-5-5"),
            ResponseFormatSupport::None
        );

        let mut request = make_request();
        request.model = "claude-opus-5-5".to_string();
        request.response_format = Some(JsonSchemaFormat {
            name: "review_verdict".to_string(),
            schema: serde_json::json!({"type": "object"}),
            strict: true,
        });
        let mut stream = crate::Provider::send(&provider, request).await.unwrap();
        let mut text = String::new();
        while let Some(event) = futures_util::StreamExt::next(&mut stream).await {
            if let crate::ProviderEvent::TextDelta { text: delta } = event.unwrap() {
                text.push_str(&delta);
            }
        }
        assert_eq!(text, "hi");
        let body = &server.requests()[0];
        assert!(
            body.get("output_config").is_none() || body["output_config"].get("format").is_none(),
            "a third-party endpoint is never sent the format: {body}"
        );
    }

    /// The first-party endpoint takes the schema and answers it.
    #[test]
    fn the_first_party_endpoint_supports_the_schema() {
        let provider = AnthropicProvider::new(
            None,
            "claude-opus-5-5",
            Arc::new(crate::credential::StaticKey::new("k")),
            BTreeMap::new(),
            &crate::kinds::HttpOptions::default(),
        );
        assert_eq!(provider.endpoint, "https://api.anthropic.com/v1/messages");
        assert!(provider.first_party());
        assert_eq!(
            provider.response_format_support("claude-opus-5-5"),
            ResponseFormatSupport::Schema
        );
    }
}
