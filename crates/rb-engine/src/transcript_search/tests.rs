use super::*;
use rb_agent::session::SessionRecord;

#[test]
fn excerpts_keep_the_match_after_case_expansion_and_long_unicode_text() {
    let body = format!("{}İstanbul Café\t☀{}", "界".repeat(400), "×".repeat(400));
    let excerpt = excerpt(&body, "café").unwrap();
    assert!(excerpt.contains("İstanbul Café ☀"), "{excerpt}");
    assert!(excerpt.starts_with('…') && excerpt.ends_with('…'));
    assert!(excerpt.chars().count() < 130);
}

#[test]
fn search_does_not_expose_instructions_or_tool_output_without_opt_in() {
    let system = TranscriptMessage::system_text("private system");
    let skill = TranscriptMessage::skill_invocation("test", "here", "private instruction");
    let result = TranscriptMessage::new(
        Role::Tool,
        vec![ContentBlock::ToolResult {
            tool_use_id: "one".into(),
            output: "private result".into(),
            is_error: false,
            tool_name: None,
            input: None,
            display: None,
            modified_by: Vec::new(),
            cleared_at: None,
            images: Vec::new(),
        }],
    );
    for message in [&system, &skill, &result] {
        assert_eq!(hit(message, "private", false), None);
    }
    assert_eq!(hit(&system, "private", true), None);
    assert_eq!(hit(&skill, "private", true), None);
    assert_eq!(
        hit(&result, "private", true),
        Some(("private result".into(), true))
    );
    assert_eq!(
        hit(&skill, "/test", false),
        Some(("/test here".into(), false))
    );
}

#[tokio::test]
async fn scans_an_old_reply_but_never_a_child_or_text_replaced_by_a_rewind() {
    let dir = rb_testing::TestDir::new();
    let store = SessionStore::new(dir.join("sessions"));
    let mut record = SessionRecord::new("fake", "model", "/project");
    record.messages = vec![
        TranscriptMessage::user_text("first prompt"),
        TranscriptMessage::assistant_text("The answer was Willow"),
        TranscriptMessage::user_text("next prompt"),
        TranscriptMessage::assistant_text("final answer"),
    ];
    let reply = record.messages[1].id.clone();
    store.save(&record).await.unwrap();
    let mut child = SessionRecord::new("fake", "model", "/project");
    child.parent_id = Some(record.id.clone());
    child.messages = vec![TranscriptMessage::assistant_text("willow")];
    store.save(&child).await.unwrap();
    let mut elsewhere = SessionRecord::new("fake", "model", "/other");
    elsewhere.messages = vec![TranscriptMessage::user_text("willow")];
    store.save(&elsewhere).await.unwrap();

    let entries = store.logs_for_search(Some("/project")).unwrap();
    let page = scan(&store, entries.clone(), "willow", false, None).unwrap();
    assert_eq!(page.scanned, 1);
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].message_id, reply);
    assert_eq!(page.hits[0].turn, 1);
    assert_eq!(page.hits[0].role, Role::Assistant);
    let all = scan(
        &store,
        store.logs_for_search(None).unwrap(),
        "willow",
        false,
        None,
    )
    .unwrap();
    assert_eq!(all.hits.len(), 2);

    record.messages.truncate(1);
    store.save(&record).await.unwrap();
    let stale = scan(&store, entries, "willow", false, None).unwrap();
    assert_eq!(stale.skipped, 1);
    let fresh = scan(
        &store,
        store.logs_for_search(Some("/project")).unwrap(),
        "willow",
        false,
        None,
    )
    .unwrap();
    assert_eq!(fresh.scanned, 1);
    assert!(fresh.hits.is_empty());
}

#[tokio::test]
async fn pages_do_not_repeat_or_drop_messages_or_read_oversized_logs() {
    let dir = rb_testing::TestDir::new();
    let store = SessionStore::new(dir.join("sessions"));
    let mut record = SessionRecord::new("fake", "model", "/project");
    record.messages = (0..MAX_HITS + 3)
        .map(|n| TranscriptMessage::user_text(format!("message {n}")))
        .collect();
    store.save(&record).await.unwrap();
    let mut entries = store.logs_for_search(None).unwrap();
    let first = scan(&store, entries.clone(), "message", false, None).unwrap();
    assert_eq!(first.hits.len(), MAX_HITS);
    let second = scan(&store, entries.clone(), "message", false, first.next).unwrap();
    assert!(second.next.is_none());
    let turns: Vec<_> = first
        .hits
        .iter()
        .chain(&second.hits)
        .map(|h| h.turn)
        .collect();
    assert_eq!(turns, (1..=MAX_HITS + 3).rev().collect::<Vec<_>>());
    entries[0].stamp.len = MAX_BYTES + 1;
    let too_big = scan(&store, entries, "message", false, None).unwrap();
    assert_eq!((too_big.scanned, too_big.skipped), (0, 1));
}
