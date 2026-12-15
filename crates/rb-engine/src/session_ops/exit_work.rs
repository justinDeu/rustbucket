//! Capture the work that closing a session will tear down. Take the
//! snapshot before cancellation can erase a child's roster entry. Append
//! it only after the turn has stopped writing tool results.
use crate::Engine;
use rb_ipc::{AgentRunStatus, JobStatus};
use rb_schema::hook::{NoteLifetime, OnCompact};
use rb_schema::transcript::{ContentBlock, Role, TranscriptMessage};

impl Engine {
    pub(crate) async fn exit_work(&self, session: &str) -> Option<TranscriptMessage> {
        let mut rows = Vec::new();
        for run in self.spawns.roster_of(session) {
            if run.status == AgentRunStatus::Running {
                rows.push(format!(
                    "Agent @{} ({}, run {}) — {}",
                    run.alias,
                    run.agent,
                    run.run_id,
                    run.focus.as_deref().unwrap_or("no task label")
                ));
            }
        }
        let members = self
            .team_runtime
            .teams
            .read()
            .await
            .running_members(session);
        for (team, member, child) in members {
            rows.push(format!("Team {team} — {member} (session {child})"));
        }
        for job in self.job_snapshot(session) {
            if job.status == JobStatus::Running {
                rows.push(format!(
                    "Job {} — {} (log {})",
                    job.id, job.command, job.log_path
                ));
            }
        }
        for (id, parent, command) in self.monitors.armed().await {
            if parent == session {
                rows.push(format!("Monitor {id} — {command}"));
            }
        }
        if rows.is_empty() {
            return None;
        }
        let mut text = format!(
            "Work still active when this session began closing at {}. These are historical records. Nothing was restarted. Verify results and ask before restarting unless the user has requested it.",
            rb_schema::time::rfc3339_now()
        );
        for (i, row) in rows.iter().enumerate() {
            if text.len() >= 8192 {
                text.push_str(&format!("\n… {} more", rows.len() - i));
                break;
            }
            let line = row.split_whitespace().collect::<Vec<_>>().join(" ");
            text.push_str("\n- ");
            let end = line.floor_char_boundary(line.len().min(512));
            text.push_str(&line[..end]);
            if end < line.len() {
                text.push('…');
            }
        }
        Some(TranscriptMessage::new(
            Role::Note,
            vec![ContentBlock::Reminder {
                source: "core".into(),
                kind: "exit_work".into(),
                key: "core.exit_work".into(),
                text: rb_agent::inject::mark_instruction_shapes(&text, "work at session exit"),
                attach: None,
                lifetime: NoteLifetime::Kept,
                on_compact: OnCompact::Drop,
                untrusted: true,
            }],
        ))
    }
}
