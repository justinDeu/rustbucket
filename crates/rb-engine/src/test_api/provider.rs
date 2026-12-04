//! The scripted provider of `rb.test.session`.
//!
//! A [`Router`] answers every request of a test engine from queues of scripted
//! responses, one queue per conversation: the main session's, and one for each
//! child the test scripted. A child is found by its task, which its first
//! request carries in its last user message. The router records every
//! request, so a spec can assert on what the model was sent.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use rb_providers::{
    ChannelStream, Provider, ProviderEvent, ProviderEventStream, ProviderRequest, StopReason,
};
use rb_schema::transcript::{ContentBlock, Role};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// One block of a scripted response.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Text(String),
    Thinking(String),
    Tool {
        id: Option<String>,
        name: String,
        input: Value,
    },
}

/// What the model answers one request with.
pub type Response = Vec<Block>;

/// Read `{ text }`, `{ thinking }` and `{ tool, input, id? }` entries.
pub fn parse_responses(value: &Value) -> Result<Vec<Response>, String> {
    // An empty Lua table has no kind: `{}` is no responses.
    let none = Vec::new();
    let list = match value {
        Value::Null => &none,
        Value::Object(map) if map.is_empty() => &none,
        other => other
            .as_array()
            .ok_or("responses must be a list of responses")?,
    };
    list.iter()
        .enumerate()
        .map(|(index, response)| {
            let blocks = match response {
                Value::Object(map) if map.is_empty() => &none,
                other => other
                    .as_array()
                    .ok_or_else(|| format!("responses[{}] must be a list of blocks", index + 1))?,
            };
            blocks
                .iter()
                .map(|block| {
                    parse_block(block).map_err(|e| format!("responses[{}]: {e}", index + 1))
                })
                .collect()
        })
        .collect()
}

fn parse_block(block: &Value) -> Result<Block, String> {
    let object = block.as_object().ok_or("a block must be a table")?;
    if let Some(text) = object.get("text") {
        return Ok(Block::Text(
            text.as_str().ok_or("`text` must be a string")?.to_string(),
        ));
    }
    if let Some(text) = object.get("thinking") {
        return Ok(Block::Thinking(
            text.as_str()
                .ok_or("`thinking` must be a string")?
                .to_string(),
        ));
    }
    if let Some(tool) = object.get("tool") {
        let name = tool.as_str().ok_or("`tool` must be a string")?.to_string();
        let input = object.get("input").cloned().unwrap_or_else(|| json!({}));
        let id = match object.get("id") {
            Some(Value::String(id)) => Some(id.clone()),
            None | Some(Value::Null) => None,
            Some(_) => return Err("`id` must be a string".to_string()),
        };
        return Ok(Block::Tool { id, name, input });
    }
    Err("a block has `text`, `thinking` or `tool`".to_string())
}

/// A request as a spec reads it: what the driver would send.
pub fn request_json(request: &ProviderRequest) -> Value {
    json!({
        "model": request.model,
        "session_id": request.session_id,
        "system": request.system.iter()
            .map(|block| json!({ "text": block.text, "cache": block.cache }))
            .collect::<Vec<_>>(),
        "messages": request.messages.iter()
            .map(|message| json!({
                "role": role_name(message.role),
                "content": message.content,
            }))
            .collect::<Vec<_>>(),
        "tools": request.tools.iter()
            .map(|tool| json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.input_schema,
            }))
            .collect::<Vec<_>>(),
        "note_render": match request.note_render {
            rb_providers::NoteRender::System => "system",
            rb_providers::NoteRender::Text => "text",
        },
        // The Messages API body the Anthropic driver builds from it, for
        // assertions about where a note lands on the wire.
        "wire": rb_providers::anthropic::anthropic_transform(request, &request.model, None),
    })
}

pub fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
        Role::Note => "note",
    }
}

/// The text of the last user message of a request.
fn last_user_text(request: &ProviderRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

struct Child {
    task: String,
    responses: VecDeque<Response>,
}

#[derive(Default)]
struct Inner {
    /// The responses left, by the session that will consume them.
    queues: HashMap<String, VecDeque<Response>>,
    /// Scripted children no request has claimed yet.
    unclaimed: Vec<Child>,
    /// Every request and the conversation it belongs to, oldest first.
    requests: Vec<(Option<String>, ProviderRequest)>,
    next_call: u64,
}

#[derive(Default)]
pub struct Router {
    inner: Mutex<Inner>,
}

impl Router {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Replace the responses `session` will get.
    pub fn script(&self, session: &str, responses: Vec<Response>) {
        self.lock()
            .queues
            .insert(session.to_string(), responses.into());
    }

    /// Script a child agent that will be started with `task`.
    pub fn script_child(&self, task: &str, responses: Vec<Response>) {
        self.lock().unclaimed.push(Child {
            task: task.to_string(),
            responses: responses.into(),
        });
    }

    /// How many scripted responses `session` has not used.
    pub fn unused(&self, session: &str) -> usize {
        self.lock().queues.get(session).map_or(0, VecDeque::len)
    }

    /// The requests `session` sent, oldest first.
    pub fn requests_of(&self, session: &str) -> Vec<ProviderRequest> {
        self.lock()
            .requests
            .iter()
            .filter(|(id, _)| id.as_deref() == Some(session))
            .map(|(_, request)| request.clone())
            .collect()
    }

    /// The child scripts no request claimed: a child that never started.
    pub fn unclaimed(&self) -> Vec<String> {
        self.lock()
            .unclaimed
            .iter()
            .map(|child| child.task.clone())
            .collect()
    }
}

fn events(response: Response, call: u64) -> Vec<ProviderEvent> {
    let mut out = vec![ProviderEvent::MessageStart];
    let mut tools = 0;
    for block in response {
        match block {
            Block::Text(text) => out.push(ProviderEvent::TextDelta { text }),
            Block::Thinking(text) => {
                out.push(ProviderEvent::ThinkingDelta { text: text.clone() });
                out.push(ProviderEvent::ThinkingDone {
                    text,
                    signature: None,
                    replay: None,
                });
            }
            Block::Tool { id, name, input } => {
                tools += 1;
                let id = id.unwrap_or_else(|| format!("call-{call}-{tools}"));
                out.push(ProviderEvent::ToolUseStart {
                    id: id.clone(),
                    name,
                });
                out.push(ProviderEvent::ToolUseDelta {
                    id: id.clone(),
                    partial_json: input.to_string(),
                });
                out.push(ProviderEvent::ToolUseStop { id });
            }
        }
    }
    out.push(ProviderEvent::MessageStop {
        stop_reason: if tools > 0 {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        },
        usage: None,
    });
    out
}

#[async_trait]
impl Provider for Router {
    async fn send(&self, request: ProviderRequest) -> Result<ProviderEventStream> {
        let (response, call) = {
            let mut inner = self.lock();
            let session = request.session_id.clone();
            inner.next_call += 1;
            let call = inner.next_call;
            if let Some(session) = &session
                && !inner.queues.contains_key(session)
            {
                let text = last_user_text(&request);
                if let Some(at) = inner
                    .unclaimed
                    .iter()
                    .position(|child| text.contains(&child.task))
                {
                    let child = inner.unclaimed.remove(at);
                    inner.queues.insert(session.clone(), child.responses);
                }
            }
            let response = session
                .as_ref()
                .and_then(|session| inner.queues.get_mut(session))
                .and_then(VecDeque::pop_front);
            let label = session.clone().unwrap_or_else(|| "no session".to_string());
            inner.requests.push((session, request));
            match response {
                Some(response) => (response, call),
                None => {
                    return Err(anyhow!(
                        "the scripted provider has no response left for request {call} ({label}): \
                         the spec scripted too few responses"
                    ));
                }
            }
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        for event in events(response, call) {
            let _ = tx.send(Ok(event));
        }
        Ok(Box::pin(ChannelStream::new(rx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_read_text_thinking_and_tool_blocks() {
        let parsed = parse_responses(&json!([
            [{"thinking": "hmm"}, {"text": "hi"}],
            [{"tool": "shell", "input": {"command": "ls"}, "id": "c1"}],
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            vec![
                vec![Block::Thinking("hmm".into()), Block::Text("hi".into())],
                vec![Block::Tool {
                    id: Some("c1".into()),
                    name: "shell".into(),
                    input: json!({"command": "ls"}),
                }],
            ]
        );
    }

    #[test]
    fn a_bad_block_names_its_response() {
        let err = parse_responses(&json!([[{"text": "a"}], [{"nope": 1}]])).unwrap_err();
        assert!(err.starts_with("responses[2]"), "{err}");
        let err = parse_responses(&json!({"text": "a"})).unwrap_err();
        assert!(err.contains("list"), "{err}");
    }

    #[test]
    fn a_response_with_a_tool_stops_for_tool_use_and_one_without_ends_the_turn() {
        let with_tool = events(
            vec![Block::Tool {
                id: None,
                name: "x".into(),
                input: json!({}),
            }],
            3,
        );
        assert!(matches!(
            with_tool.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                ..
            })
        ));
        assert!(
            with_tool
                .iter()
                .any(|e| matches!(e, ProviderEvent::ToolUseStart { id, .. } if id == "call-3-1"))
        );
        let plain = events(vec![Block::Text("a".into())], 4);
        assert!(matches!(
            plain.last(),
            Some(ProviderEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                ..
            })
        ));
    }
}
