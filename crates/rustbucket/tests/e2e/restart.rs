//! A daemon restart while a call waits for approval, then a resume.

use crate::harness::{
    Env, Holder, Script, Wire, call_ids, open_tool_uses, per_dialect, result_ids,
};
use serde_json::json;

per_dialect!(a_restart_with_a_pending_approval_resumes_to_a_usable_session);

async fn a_restart_with_a_pending_approval_resumes_to_a_usable_session(wire: Wire) {
    let env = Env::with_wire(
        Script::new()
            .tool("call_1", "shell", json!({"command": "touch ran.marker"}))
            .text("picked up again"),
        wire,
    )
    .await;
    let daemon = env.serve().await;
    let (mut holder, id) = Holder::open(&env, None).await;
    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "make the marker"}}))
        .await;
    holder.until("BatchApprovalRequested").await;

    holder.leave().await;
    env.stop(daemon).await;
    let _daemon = env.serve().await;
    let (mut holder, resumed) = Holder::open(&env, Some(&id)).await;
    assert_eq!(resumed, id);

    holder
        .send(json!({"SendMessage": {"session_id": id, "content": "go on"}}))
        .await;
    holder.until("TurnReady").await;

    assert!(
        !env.work_dir.join("ran.marker").exists(),
        "a call nobody approved must not run after the restart"
    );
    let requests = env.server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        call_ids(wire, &requests[1]),
        ["call_1"],
        "the resumed request replays the call"
    );
    assert_eq!(
        result_ids(wire, &requests[1]),
        ["call_1"],
        "and answers it, so the dialect accepts the request"
    );
    let record = env.store().peek(&id).await.expect("load the session");
    assert_eq!(open_tool_uses(&record), Vec::<String>::new());
}
