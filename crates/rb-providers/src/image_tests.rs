//! Request shapes of images in every driver: one picture in a user message
//! and one in a tool result, each as the API wants it, and the line of text
//! a driver sends when it has no bytes for a block.

use crate::anthropic::anthropic_transform;
use crate::openai::build_codex_body;
use crate::openai_compat::{ChatDialect, build_chat_completions_body};
use crate::{ImageBytes, ProviderMessage, ProviderRequest, SystemBlock};
use base64::Engine as _;
use rb_schema::transcript::{ContentBlock, ImageRef, Role};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

const MODEL: &str = "claude-opus-5-5";
const PIXELS: &[u8] = b"\x89PNG-not-really-pixels";

fn b64() -> String {
    base64::engine::general_purpose::STANDARD.encode(PIXELS)
}

fn image(name: &str, hash: &str) -> ImageRef {
    ImageRef {
        hash: hash.repeat(64),
        media_type: "image/png".into(),
        bytes: PIXELS.len() as u64,
        width: 640,
        height: 480,
        name: Some(name.into()),
        original: None,
    }
}

fn bytes_of(images: &[&ImageRef]) -> ImageBytes {
    let map: HashMap<String, Arc<Vec<u8>>> = images
        .iter()
        .map(|i| (i.hash.clone(), Arc::new(PIXELS.to_vec())))
        .collect();
    ImageBytes::new(map)
}

fn user_with_image(image: &ImageRef) -> ProviderMessage {
    ProviderMessage {
        role: Role::User,
        content: vec![
            ContentBlock::Image(image.clone()),
            ContentBlock::Text {
                text: "what is wrong in [Image #1]?".into(),
            },
        ],
    }
}

fn call(id: &str) -> ProviderMessage {
    ProviderMessage {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolUse {
            id: id.into(),
            name: "read_file".into(),
            input: json!({"path": "logo.png"}),
            preview: None,
        }],
    }
}

fn result_with_image(id: &str, image: &ImageRef) -> ProviderMessage {
    ProviderMessage {
        role: Role::Tool,
        content: vec![ContentBlock::ToolResult {
            tool_use_id: id.into(),
            output: "[image file logo.png: png 1 KB. The picture is attached.]".into(),
            is_error: false,
            tool_name: Some("read_file".into()),
            input: None,
            display: None,
            modified_by: Vec::new(),
            cleared_at: None,
            images: vec![image.clone()],
        }],
    }
}

fn request(messages: Vec<ProviderMessage>, images: ImageBytes) -> ProviderRequest {
    ProviderRequest {
        model: MODEL.into(),
        system: vec![SystemBlock {
            text: "You are a coding agent.".into(),
            cache: true,
        }],
        messages,
        max_tokens: Some(4096),
        images,
        ..Default::default()
    }
}

// ---- Anthropic ------------------------------------------------------------

fn anthropic_messages(req: &ProviderRequest) -> Vec<Value> {
    anthropic_transform(req, MODEL, None)["messages"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn anthropic_sends_a_user_image_as_a_base64_block_after_its_label() {
    let pasted = image("Image #1", "a");
    let req = request(vec![user_with_image(&pasted)], bytes_of(&[&pasted]));
    let messages = anthropic_messages(&req);
    let content = messages[0]["content"].as_array().unwrap();
    assert_eq!(content[0], json!({"type": "text", "text": "[Image #1]"}));
    assert_eq!(
        content[1],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": b64()}})
    );
    assert_eq!(content[2]["text"], "what is wrong in [Image #1]?");
}

#[test]
fn anthropic_puts_a_result_image_inside_the_tool_result() {
    let file = image("logo.png", "b");
    let req = request(
        vec![
            ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "look at logo.png".into(),
                }],
            },
            call("c1"),
            result_with_image("c1", &file),
        ],
        bytes_of(&[&file]),
    );
    let messages = anthropic_messages(&req);
    let result = &messages[2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "c1");
    assert_eq!(result["content"][0]["type"], "text");
    assert_eq!(
        result["content"][1],
        json!({"type": "text", "text": "[Image: logo.png]"})
    );
    assert_eq!(
        result["content"][2],
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": b64()}})
    );
}

#[test]
fn a_result_without_images_keeps_its_plain_string_content() {
    let req = request(
        vec![
            ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text { text: "go".into() }],
            },
            call("c1"),
            ProviderMessage {
                role: Role::Tool,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "c1".into(),
                    output: "text".into(),
                    is_error: false,
                    tool_name: None,
                    input: None,
                    display: None,
                    modified_by: Vec::new(),
                    cleared_at: None,
                    images: Vec::new(),
                }],
            },
        ],
        ImageBytes::default(),
    );
    assert_eq!(anthropic_messages(&req)[2]["content"][0]["content"], "text");
}

// ---- OpenAI Chat Completions ----------------------------------------------

fn chat_messages(req: &ProviderRequest) -> Vec<Value> {
    build_chat_completions_body(req, "glm-4.7", ChatDialect::Generic, None)["messages"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn chat_sends_a_user_image_as_an_image_url_part() {
    let pasted = image("Image #1", "a");
    let req = request(vec![user_with_image(&pasted)], bytes_of(&[&pasted]));
    let messages = chat_messages(&req);
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(
        messages[1]["content"],
        json!([
            {"type": "text", "text": "[Image #1]"},
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", b64())}},
            {"type": "text", "text": "what is wrong in [Image #1]?"},
        ])
    );
}

#[test]
fn chat_sends_a_text_only_message_as_a_plain_string() {
    let req = request(
        vec![ProviderMessage {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
        }],
        ImageBytes::default(),
    );
    assert_eq!(chat_messages(&req)[1]["content"], "hi");
}

#[test]
fn chat_sends_result_images_in_a_user_message_behind_the_tool_messages() {
    let file = image("logo.png", "b");
    let other = image("other.png", "c");
    let req = request(
        vec![
            ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: "look".into(),
                }],
            },
            ProviderMessage {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::ToolUse {
                        id: "c1".into(),
                        name: "read_file".into(),
                        input: json!({}),
                        preview: None,
                    },
                    ContentBlock::ToolUse {
                        id: "c2".into(),
                        name: "read_file".into(),
                        input: json!({}),
                        preview: None,
                    },
                ],
            },
            result_with_image("c1", &file),
            result_with_image("c2", &other),
        ],
        bytes_of(&[&file, &other]),
    );
    let messages = chat_messages(&req);
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    // Both tool messages come before the user message that carries pictures:
    // another role between them would orphan a call.
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "tool", "user"]
    );
    let parts = messages[5]["content"].as_array().unwrap();
    assert_eq!(parts.iter().filter(|p| p["type"] == "image_url").count(), 2);
    assert!(parts[0]["text"].as_str().unwrap().contains("tool call c1"));
}

// ---- OpenAI Responses -----------------------------------------------------

fn codex_input(req: &ProviderRequest) -> Vec<Value> {
    build_codex_body(req, None, None)["input"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn codex_sends_a_user_image_as_an_input_image_part() {
    let pasted = image("Image #1", "a");
    let req = request(vec![user_with_image(&pasted)], bytes_of(&[&pasted]));
    let input = codex_input(&req);
    assert_eq!(
        input[0]["content"],
        json!([
            {"type": "input_text", "text": "[Image #1]"},
            {"type": "input_image", "image_url": format!("data:image/png;base64,{}", b64())},
            {"type": "input_text", "text": "what is wrong in [Image #1]?"},
        ])
    );
}

#[test]
fn codex_sends_a_result_image_in_the_function_call_output_list() {
    let file = image("logo.png", "b");
    let req = request(
        vec![
            ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text { text: "go".into() }],
            },
            call("c1"),
            result_with_image("c1", &file),
        ],
        bytes_of(&[&file]),
    );
    let input = codex_input(&req);
    let output = &input[2];
    assert_eq!(output["type"], "function_call_output");
    let parts = output["output"].as_array().unwrap();
    assert_eq!(parts[0]["type"], "input_text");
    assert_eq!(
        parts[2],
        json!({"type": "input_image", "image_url": format!("data:image/png;base64,{}", b64())})
    );
}

// ---- no bytes -------------------------------------------------------------

#[test]
fn a_block_with_no_bytes_is_a_line_of_text_in_every_driver() {
    let lost = image("Image #1", "d");
    let req = request(vec![user_with_image(&lost)], ImageBytes::default());
    let wires = [
        (
            "anthropic",
            anthropic_transform(&req, MODEL, None).to_string(),
        ),
        (
            "chat",
            build_chat_completions_body(&req, MODEL, ChatDialect::Generic, None).to_string(),
        ),
        ("codex", build_codex_body(&req, None, None).to_string()),
    ];
    for (driver, wire) in wires {
        assert!(
            wire.contains("[Image unavailable: Image #1 (640x480 png"),
            "{driver}"
        );
        assert!(!wire.contains("base64"), "{driver}");
    }
}

#[test]
fn a_cleared_result_sends_no_image_in_any_driver() {
    let file = image("logo.png", "b");
    let mut cleared = result_with_image("c1", &file);
    if let ContentBlock::ToolResult { cleared_at, .. } = &mut cleared.content[0] {
        *cleared_at = Some(1);
    }
    let req = request(
        vec![
            ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text { text: "go".into() }],
            },
            call("c1"),
            cleared,
        ],
        bytes_of(&[&file]),
    );
    let wires = [
        anthropic_transform(&req, MODEL, None).to_string(),
        build_chat_completions_body(&req, MODEL, ChatDialect::Generic, None).to_string(),
        build_codex_body(&req, None, None).to_string(),
    ];
    for wire in wires {
        assert!(!wire.contains(&b64()));
        assert!(wire.contains(crate::model_text::CLEARED_OUTPUT));
    }
}
