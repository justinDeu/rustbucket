//! The Codex driver against the wire test server's Responses dialect: the
//! request it builds and the reply it reads, as the codex CLI has them.

use crate::credential::StaticKey;
use crate::openai::OpenAiProvider;
use crate::{HttpOptions, Provider, ProviderEvent, ProviderMessage, ProviderRequest};
use futures_util::StreamExt;
use rb_schema::tool::{ToolCategory, ToolDescriptor, ToolPermissionSpec};
use rb_schema::transcript::{ContentBlock, Role};
use rb_testing::wire::{Script, Wire, WireServer};
use std::collections::BTreeMap;
use std::sync::Arc;

fn provider(server: &WireServer) -> OpenAiProvider {
    OpenAiProvider::new(
        "codex".to_string(),
        Some(&server.base_url(Wire::OpenAiResponses)),
        None,
        Arc::new(StaticKey::new("token")),
        BTreeMap::new(),
        &HttpOptions::default(),
    )
}

fn request() -> ProviderRequest {
    ProviderRequest {
        model: "gpt-5.4".to_string(),
        messages: vec![ProviderMessage {
            role: Role::User,
            content: vec![ContentBlock::Text {
                text: "hi".to_string(),
            }],
        }],
        session_id: Some("session-1".to_string()),
        ..Default::default()
    }
}

/// A verdict-shaped response format, the reviewer's schema.
fn verdict_format() -> crate::JsonSchemaFormat {
    crate::JsonSchemaFormat {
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
    }
}

fn tool() -> ToolDescriptor {
    ToolDescriptor {
        name: "read_file".to_string(),
        description: "Reads a file".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        category: ToolCategory::Read,
        permission: ToolPermissionSpec {
            category: ToolCategory::Read,
            params: vec![],
        },
        concurrency: Default::default(),
    }
}

/// Send `request` and return the text of the reply.
async fn reply_text(provider: &OpenAiProvider, request: ProviderRequest) -> String {
    let mut stream = provider.send(request).await.unwrap();
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        if let ProviderEvent::TextDelta { text: delta } = event.unwrap() {
            text.push_str(&delta);
        }
    }
    text
}

#[tokio::test]
async fn the_request_carries_what_the_codex_cli_sends() {
    let server = WireServer::start(Script::new().text("hello")).await;

    let text = reply_text(&provider(&server), request()).await;

    assert_eq!(text, "hello");
    let body = &server.requests()[0];
    assert_eq!(body["model"], "gpt-5.4");
    assert_eq!(body["tool_choice"], "auto");
    // A request without tools, such as a compaction or a small-model call,
    // asks for no parallel calls, as the codex CLI's compaction does.
    assert_eq!(body["parallel_tool_calls"], false);
    assert_eq!(body["tools"], serde_json::json!([]));
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(
        body["include"],
        serde_json::json!(["reasoning.encrypted_content"])
    );
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["prompt_cache_key"], "session-1");
    // No response format was requested, so no `text` at all.
    assert!(body.get("text").is_none());
    let recorded = &server.recorded()[0];
    assert_eq!(recorded.header("originator"), Some("rustbucket"));
    assert_eq!(recorded.header("session-id"), Some("session-1"));
    assert_eq!(recorded.header("thread-id"), Some("session-1"));
    assert_eq!(recorded.header("x-client-request-id"), Some("session-1"));
}

/// A turn that offers tools asks for parallel calls, as every codex CLI
/// turn does.
#[tokio::test]
async fn a_request_with_tools_asks_for_parallel_calls() {
    let server = WireServer::start(Script::new().text("hello")).await;
    let request = ProviderRequest {
        tools: vec![tool()],
        ..request()
    };

    assert_eq!(reply_text(&provider(&server), request).await, "hello");
    let body = &server.requests()[0];
    assert_eq!(body["parallel_tool_calls"], true);
    assert_eq!(body["tools"][0]["name"], "read_file");
}

/// A request that asks for structured output carries the schema as the
/// Responses API's `text.format`, and nothing else changes.
#[tokio::test]
async fn a_requested_response_format_rides_text_format() {
    let server = WireServer::start(Script::new().text("hello")).await;
    let request = ProviderRequest {
        response_format: Some(verdict_format()),
        ..request()
    };

    assert_eq!(reply_text(&provider(&server), request).await, "hello");
    let body = &server.requests()[0];
    assert_eq!(
        body["text"]["format"],
        serde_json::json!({
            "type": "json_schema",
            "name": "review_verdict",
            "strict": true,
            "schema": {
                "type": "object",
                "additionalProperties": false,
                "required": ["decision", "reason"],
                "properties": {
                    "decision": {"type": "string", "enum": ["allow", "deny", "defer"]},
                    "reason": {"type": "string", "maxLength": 300},
                },
            },
        })
    );
}

/// A backend that answers the schema with a 400 naming the parameter gets
/// the same request again without it, and never sees it again afterwards:
/// the provider remembers for its life.
#[tokio::test]
async fn a_400_naming_the_format_drops_it_once_and_for_all() {
    let server = WireServer::start(
        Script::new()
            .reply(rb_testing::wire::Reply::Http {
                status: 400,
                body: r#"{"error":{"message":"Unsupported parameter: 'text.format'","type":"invalid_request_error"}}"#.to_string(),
            })
            .text("{\"decision\":\"defer\",\"reason\":\"no schema\"}")
            .text("still no schema"),
    )
    .await;
    let provider = provider(&server);

    // Schema enforced, then the same provider asked again.
    let request = ProviderRequest {
        response_format: Some(verdict_format()),
        ..request()
    };
    assert_eq!(
        reply_text(&provider, request.clone()).await,
        "{\"decision\":\"defer\",\"reason\":\"no schema\"}"
    );
    assert!(server.requests()[0]["text"]["format"].is_object());
    // The retry went out without the parameter and the answer still parsed.
    assert_eq!(server.request_count(), 2);
    assert!(server.requests()[1].get("text").is_none());

    // The refusal is remembered: a later request never carries it again.
    assert_eq!(reply_text(&provider, request).await, "still no schema");
    assert!(server.requests()[2].get("text").is_none());
    use crate::Provider;
    assert_eq!(
        provider.response_format_support("gpt-5.4"),
        crate::ResponseFormatSupport::None
    );
}

/// A 400 about something else is not the refusal: it surfaces as the error.
#[tokio::test]
async fn an_unrelated_400_is_not_the_format_fallback() {
    let server = WireServer::start(Script::new().reply(rb_testing::wire::Reply::Http {
        status: 400,
        body: r#"{"error":{"message":"max_tokens is too large"}}"#.to_string(),
    }))
    .await;
    let request = ProviderRequest {
        response_format: Some(verdict_format()),
        ..request()
    };

    let error = match provider(&server).send(request).await {
        Err(error) => error,
        Ok(_) => panic!("the 400 must fail the request"),
    };
    assert!(error.to_string().contains("400"), "{error}");
    assert_eq!(server.request_count(), 1, "no second request was sent");
}
