//! Golden files for the session format: one literal JSON file per
//! `ContentBlock` variant in `tests/golden/`, and session files from several
//! builds. Each literal is parsed into its type, written back and compared as
//! JSON, so a change to a serde attribute, a field name or a default shows up
//! as a failure here before it reaches a saved session. The wire goldens are
//! `rb-ipc`'s.
//!
//! Golden files alone catch changes to existing variants only. `block_file`
//! has no wildcard arm, so a block added later does not compile until it is
//! named here, and the variant list read back from serde fails the test
//! until its file exists.

use crate::session::{SessionRecord, SessionTitle};
use crate::transcript::{ContentBlock, KnownType};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::path::PathBuf;

fn golden_path(dir: &str, name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(dir)
        .join(format!("{name}.json"))
}

fn read_golden(dir: &str, name: &str) -> String {
    let path = golden_path(dir, name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("golden file {}: {e}", path.display()))
}

/// File names, without the extension, in a golden directory. Sorted.
fn golden_names(dir: &str) -> Vec<String> {
    let path = golden_path(dir, "x");
    let mut names: Vec<String> = std::fs::read_dir(path.parent().unwrap())
        .unwrap_or_else(|e| panic!("golden directory {dir}: {e}"))
        .map(|entry| entry.unwrap().path())
        .map(|path| {
            assert_eq!(
                path.extension().and_then(|e| e.to_str()),
                Some("json"),
                "{} is not a .json file",
                path.display()
            );
            path.file_stem().unwrap().to_string_lossy().to_string()
        })
        .collect();
    names.sort();
    names
}

/// The serde tag of every variant of `T`, read from the error serde gives
/// for a tag it does not know. `probe` is an input with such a tag.
fn variant_tags<T: DeserializeOwned>(probe: Value) -> Vec<String> {
    let Err(error) = serde_json::from_value::<T>(probe) else {
        panic!("the probe tag was accepted");
    };
    let message = error.to_string();
    let mut tags: Vec<String> = message
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect();
    // The first quoted word is the probe itself.
    tags.remove(0);
    assert!(!tags.is_empty(), "no variants in: {message}");
    tags.sort();
    tags
}

fn block_file(block: &ContentBlock) -> &'static str {
    match block {
        ContentBlock::Text { .. } => "text",
        ContentBlock::Thinking { .. } => "thinking",
        ContentBlock::ToolUse { .. } => "tool_use",
        ContentBlock::ToolResult { .. } => "tool_result",
        ContentBlock::FileMention { .. } => "file_mention",
        ContentBlock::SkillInvocation { .. } => "skill_invocation",
        ContentBlock::MonitorNotice { .. } => "monitor_notice",
        ContentBlock::Compaction { .. } => "compaction",
        ContentBlock::JobNotice { .. } => "job_notice",
        ContentBlock::AgentNotice { .. } => "agent_notice",
        ContentBlock::ResourceMention { .. } => "resource_mention",
        ContentBlock::Reminder { .. } => "reminder",
        ContentBlock::OutputsCleared { .. } => "outputs_cleared",
        ContentBlock::CommandNotice { .. } => "command_notice",
        ContentBlock::Image(_) => "image",
        ContentBlock::Unknown(_) => "unknown",
    }
}

/// `ContentBlock` keeps a block of a type it does not know, so serde lists
/// no variants for an unknown tag. `KnownType` comes from the same variant
/// list and does.
#[test]
fn every_content_block_variant_has_a_golden_file() {
    let tags = variant_tags::<KnownType>(json!("__probe__"));
    for tag in &tags {
        let text = read_golden("content_block", tag);
        let literal: Value = serde_json::from_str(&text).unwrap();
        let parsed: ContentBlock = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("content_block/{tag}.json does not parse: {e}"));
        assert_eq!(block_file(&parsed), tag, "content_block/{tag}.json");
        assert_eq!(serde_json::to_value(&parsed).unwrap(), literal, "{tag}");
    }
    assert_eq!(golden_names("content_block"), tags);
}

/// A block of a type this build does not know loads and writes back as it
/// came. One of a known type that does not parse is still an error.
#[test]
fn an_unknown_content_block_is_kept_as_it_came() {
    let text = read_golden("content_block_more", "unknown");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let parsed: ContentBlock = serde_json::from_str(&text).unwrap();
    assert!(matches!(&parsed, ContentBlock::Unknown(value) if *value == literal));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), literal);

    let broken = json!({ "type": "tool_result", "output": 7 });
    assert!(serde_json::from_value::<ContentBlock>(broken).is_err());
    assert!(serde_json::from_value::<ContentBlock>(json!({ "text": "x" })).is_err());
}

/// A boundary written before `preserve` loads with an empty map and writes
/// back without it. A cleared result carries its marker on the wire and
/// writes it back.
#[test]
fn compaction_preserve_and_cleared_results_round_trip() {
    let text = read_golden("content_block_more", "compaction_without_preserve");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let parsed: ContentBlock = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &parsed,
        ContentBlock::Compaction { preserve, .. } if preserve.is_empty()
    ));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), literal);

    let text = read_golden("content_block", "compaction");
    let parsed: ContentBlock = serde_json::from_str(&text).unwrap();
    let ContentBlock::Compaction { preserve, .. } = &parsed else {
        panic!("not a compaction");
    };
    assert_eq!(preserve["todo"], json!({ "open": 2 }));
    assert_eq!(preserve["plan"], "plan.md");

    let text = read_golden("content_block_more", "tool_result_cleared");
    let literal: Value = serde_json::from_str(&text).unwrap();
    let parsed: ContentBlock = serde_json::from_str(&text).unwrap();
    assert!(matches!(
        &parsed,
        ContentBlock::ToolResult {
            cleared_at: Some(1_760_000_000),
            ..
        }
    ));
    assert_eq!(serde_json::to_value(&parsed).unwrap(), literal);
    let plain: ContentBlock =
        serde_json::from_str(&read_golden("content_block", "tool_result")).unwrap();
    assert!(matches!(
        &plain,
        ContentBlock::ToolResult {
            cleared_at: None,
            ..
        }
    ));
}

/// Images in a transcript: an image block with and without an original,
/// and a tool result that carries images. Every optional part is absent
/// from the older goldens, which still round trip unchanged.
#[test]
fn image_blocks_round_trip() {
    let literal =
        |dir: &str, name: &str| -> Value { serde_json::from_str(&read_golden(dir, name)).unwrap() };

    for name in ["image_downscaled", "tool_result_with_images"] {
        let text = read_golden("content_block_more", name);
        let parsed: ContentBlock = serde_json::from_str(&text).unwrap();
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            literal("content_block_more", name),
            "{name} changed on a round trip"
        );
    }
    let downscaled: ContentBlock =
        serde_json::from_str(&read_golden("content_block_more", "image_downscaled")).unwrap();
    assert!(matches!(
        &downscaled,
        ContentBlock::Image(image) if image.original.is_some() && image.name.as_deref() == Some("Image #1")
    ));
    let plain: ContentBlock = serde_json::from_str(&read_golden("content_block", "image")).unwrap();
    assert!(matches!(
        &plain,
        ContentBlock::Image(image) if image.original.is_none() && image.name.is_none()
    ));
    let result: ContentBlock = serde_json::from_str(&read_golden(
        "content_block_more",
        "tool_result_with_images",
    ))
    .unwrap();
    assert!(matches!(
        &result,
        ContentBlock::ToolResult { images, .. } if images.len() == 1
    ));
    let plain_result: ContentBlock =
        serde_json::from_str(&read_golden("content_block", "tool_result")).unwrap();
    assert!(matches!(
        &plain_result,
        ContentBlock::ToolResult { images, .. } if images.is_empty()
    ));
}

/// A block of a known type never loads as `Unknown`, so a malformed one in
/// a session file is an error rather than a block kept and never drawn.
#[test]
fn a_known_content_block_type_never_loads_as_unknown() {
    for tag in variant_tags::<KnownType>(json!("__probe__")) {
        let block = json!({ "type": tag, "__malformed__": true });
        if let Ok(parsed) = serde_json::from_value::<ContentBlock>(block) {
            assert_eq!(block_file(&parsed), tag);
        }
    }
}

/// `needle` is inside `haystack`: every object key and every array element
/// of the needle is there, with an equal scalar at the end.
fn contains(haystack: &Value, needle: &Value) -> bool {
    match (haystack, needle) {
        (Value::Object(h), Value::Object(n)) => n
            .iter()
            .all(|(key, value)| h.get(key).is_some_and(|found| contains(found, value))),
        (Value::Array(h), Value::Array(n)) => {
            h.len() == n.len() && h.iter().zip(n).all(|(found, value)| contains(found, value))
        }
        _ => haystack == needle,
    }
}

fn session_value(dir: &str, name: &str) -> (Value, SessionRecord) {
    let text = read_golden(dir, name);
    let literal: Value = serde_json::from_str(&text).unwrap();
    let record: SessionRecord = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{dir}/{name}.json does not parse: {e}"));
    (literal, record)
}

/// Files in the shape the serializer writes today.
#[test]
fn current_session_files_round_trip_exactly() {
    let names = golden_names("session");
    assert_eq!(
        names,
        [
            "every_field",
            "forked_and_rewound",
            "plain",
            "with_entries",
            "with_monitors",
            "with_notes",
            "with_prompt"
        ]
    );
    for name in names {
        let (literal, record) = session_value("session", &name);
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            literal,
            "session/{name}.json changed on a round trip"
        );
    }
}

/// Fields added to the record after 1bce100 are all set in one file, so a
/// rename of any of them breaks a parse here.
#[test]
fn one_session_file_sets_every_field_added_since_1bce100() {
    let (literal, record) = session_value("session", "every_field");
    for field in [
        "workspace_roots",
        "cost_usd",
        "model_usage",
        "title",
        "parent_id",
        "event_epoch",
    ] {
        assert!(!literal[field].is_null(), "{field} is not set");
    }
    assert_eq!(record.workspace_roots.len(), 2);
    assert_eq!(record.cost_usd, Some(0.0731));
    assert_eq!(record.model_usage.len(), 2);
    assert_eq!(record.model_usage[0].cost_usd, Some(0.0731));
    assert_eq!(record.model_usage[1].model, "gpt-5.5");
    assert_eq!(record.model_usage[1].cost_usd, None);
    assert_eq!(
        record.title,
        Some(SessionTitle::user("what changed in the notes"))
    );
    assert_eq!(record.parent_id.as_deref(), Some("golden-plain"));
    assert_eq!(record.event_epoch, 3);
}

/// A session file written before per-model totals loads with none.
#[test]
fn a_session_without_model_usage_loads_with_none() {
    let (literal, plain) = session_value("session", "plain");
    assert!(literal.get("model_usage").is_none());
    assert!(plain.model_usage.is_empty());
    let (_, legacy) = session_value("session_older", "legacy_full");
    assert!(legacy.model_usage.is_empty());
}

/// A note message, a patched tool result and the note render choices load
/// as written, and a session written before them loads with none.
#[test]
fn notes_patches_and_note_render_come_from_the_file() {
    use crate::model::NoteRender;
    use crate::transcript::{NoteLifetime, OnCompact, Role};
    let (literal, record) = session_value("session", "with_notes");
    assert!(!literal["note_render"].is_null());
    assert_eq!(
        record.note_render.get("claude-opus-5-5"),
        Some(&NoteRender::System)
    );
    assert_eq!(
        record.note_render.get("claude-sonnet-5"),
        Some(&NoteRender::Text)
    );
    let note = &record.messages[3];
    assert_eq!(note.role, Role::Note);
    assert!(matches!(
        &note.content[0],
        ContentBlock::Reminder { source, on_compact: OnCompact::Keep, lifetime: NoteLifetime::Kept, untrusted: false, attach: None, .. }
            if source == "core"
    ));
    assert!(matches!(
        &note.content[1],
        ContentBlock::Reminder { lifetime: NoteLifetime::Cleared, untrusted: true, attach: Some(id), .. }
            if id == "toolu_01"
    ));
    assert!(matches!(
        &record.messages[2].content[0],
        ContentBlock::ToolResult { modified_by, .. } if modified_by == &["user:tool.result:1"]
    ));

    let (_, plain) = session_value("session", "plain");
    assert!(plain.note_render.is_empty());
}

/// The fields rewind and fork added: a session file written before them
/// loads with none, and one that sets them parses and writes back as it was.
#[test]
fn lineage_revision_and_turn_settings_come_from_the_file() {
    let (literal, record) = session_value("session", "forked_and_rewound");
    for field in ["lineage", "revision", "turn_settings"] {
        assert!(!literal[field].is_null(), "{field} is not set");
    }
    let lineage = record.lineage.as_ref().unwrap();
    assert_eq!(lineage.parent_session_id, "golden-plain");
    assert_eq!(lineage.cut_before_message_id.as_deref(), Some("m9"));
    assert_eq!(record.revision, 2);
    assert_eq!(record.turn_settings.len(), 2);
    assert_eq!(record.turn_settings[1].reasoning_effort, None);

    let (_, plain) = session_value("session", "plain");
    assert!(plain.lineage.is_none());
    assert_eq!(plain.revision, 0);
    assert!(plain.turn_settings.is_empty());
}

/// What plugins kept in a session loads as written, and a session written
/// before the field loads with none.
#[test]
fn plugin_entries_come_from_the_file() {
    let (literal, record) = session_value("session", "with_entries");
    assert!(!literal["entries"].is_null());
    assert_eq!(record.entries.len(), 3);
    assert_eq!(record.entries[0].plugin, "plugin:todo");
    assert_eq!(record.entries[0].kind, crate::session::STATE_ENTRY_KIND);
    assert_eq!(record.entries[1].at_message, 2);
    assert_eq!(record.entries[2].data["cwd"], "/home/dev/shop");

    let (literal, plain) = session_value("session", "plain");
    assert!(literal.get("entries").is_none());
    assert!(plain.entries.is_empty());
}

/// Files written by older builds, or by hand. Each loads, keeps every field
/// it has, and once written back reads and writes the same again.
#[test]
fn older_session_files_load_and_keep_their_fields() {
    let names = golden_names("session_older");
    assert_eq!(
        names,
        [
            "crash_mid_tool",
            "legacy_full",
            "legacy_minimal",
            "restart_during_approval",
            "written_at_1bce100",
        ]
    );
    for name in names {
        let (literal, record) = session_value("session_older", &name);
        let written = serde_json::to_value(&record).unwrap();
        assert!(
            contains(&written, &literal),
            "session_older/{name}.json lost a field:\n{literal:#}\nbecame\n{written:#}"
        );
        let again: SessionRecord = serde_json::from_value(written.clone()).unwrap();
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            written,
            "session_older/{name}.json is not stable once written back"
        );
    }
}

/// The prompt a session keeps, and where it was assembled again, load from
/// a session file.
#[test]
fn a_session_keeps_its_prompt_and_epochs() {
    let (_, record) = session_value("session", "with_prompt");
    let prompt = record.prompt.expect("the prompt");
    assert_eq!(prompt.blocks.len(), 2);
    assert!(prompt.blocks[0].cache && !prompt.blocks[1].cache);
    assert_eq!(prompt.plugins, ["git"]);
    assert_eq!(record.prompt_epochs.len(), 1);
    assert_eq!(
        record.prompt_epochs[0].reason,
        crate::prompt::EpochReason::Compaction
    );
    let (_, plain) = session_value("session", "plain");
    assert!(plain.prompt.is_none() && plain.prompt_epochs.is_empty());
}
