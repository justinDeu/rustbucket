//! /loop schedules a prompt, never a shell process. A timer only marks
//! work due. The ordinary scheduler decides when a wake may run and the
//! ordinary tool executor judges anything the model does on that wake.

use crate::{Engine, engine_ref::WeakEngine};
use anyhow::{Result, anyhow, ensure};
use rb_schema::hook::{Note, NoteSpec};
use rb_tools::{
    Concurrency, Tool, ToolCategory, ToolContext, ToolDescriptor, ToolOutput, ToolPermissionSpec,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::{CancellationToken, DropGuard};

const USAGE: &str = "/loop 5m <prompt> | /loop list | /loop cancel <id|all>";
const MAX_LOOPS: usize = 16;

#[derive(Default)]
pub(crate) struct Loops(Mutex<HashMap<String, Timers>>);

#[derive(Default)]
struct Timers {
    next: u64,
    active: BTreeMap<u64, Timer>,
}

struct Timer {
    interval: String,
    prompt: String,
    due: Option<Instant>,
    _stop: DropGuard,
}

fn period(word: &str) -> Result<(String, Duration)> {
    let bad = || anyhow!("Use a whole number with s, m, h or d, up to 30d. {USAGE}");
    let (amount, unit) = word
        .split_at_checked(word.len().saturating_sub(1))
        .ok_or_else(bad)?;
    let factor = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(bad()),
    };
    ensure!(amount.bytes().all(|b| b.is_ascii_digit()), bad());
    let seconds = amount
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .filter(|n| (1..=30 * 86400).contains(n))
        .ok_or_else(bad)?;
    let minutes = seconds.div_ceil(60);
    let interval = if unit == "s" {
        format!("{minutes}m")
    } else {
        format!("{}{unit}", seconds / factor)
    };
    Ok((interval, Duration::from_secs(minutes * 60)))
}

/// Accept an explicit interval at either end. Trailing units can be
/// spelled out, as in "check the build every 2 hours".
fn schedule(args: &str) -> Result<(String, Duration, &str)> {
    let (first, rest) = args
        .split_once(char::is_whitespace)
        .ok_or_else(|| anyhow!(USAGE))?;
    let (interval, every, prompt) = if first.starts_with(|c: char| c.is_ascii_digit()) {
        let (interval, every) = period(first)?;
        (interval, every, rest.trim())
    } else {
        let (prompt, duration) = args.rsplit_once(" every ").ok_or_else(|| anyhow!(USAGE))?;
        let mut words = duration.split_whitespace();
        let n = words.next().ok_or_else(|| anyhow!(USAGE))?;
        let suffix = match words.next() {
            Some("second" | "seconds" | "s") => "s",
            Some("minute" | "minutes" | "m") => "m",
            Some("hour" | "hours" | "h") => "h",
            Some("day" | "days" | "d") => "d",
            None => "",
            _ => return Err(anyhow!(USAGE)),
        };
        ensure!(words.next().is_none(), USAGE);
        let (interval, every) = period(&format!("{n}{suffix}"))?;
        (interval, every, prompt.trim())
    };
    ensure!(
        !prompt.is_empty() && prompt.chars().count() <= 2000,
        "A loop needs a prompt of 1–2000 characters."
    );
    Ok((interval, every, prompt))
}

impl Loops {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Timers>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn forget(&self, session: &str) {
        self.lock().remove(session);
    }

    fn list(&self, session: &str) -> String {
        let all = self.lock();
        let Some(timers) = all.get(session).filter(|t| !t.active.is_empty()) else {
            return format!("No active loops. {USAGE}");
        };
        timers
            .active
            .iter()
            .map(|(id, t)| {
                format!(
                    "#{id}  every {}  {}{}",
                    t.interval,
                    if t.due.is_some() { "(pending) " } else { "" },
                    t.prompt
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn cancel(&self, session: &str, id: u64) -> Result<String> {
        let removed = self
            .lock()
            .get_mut(session)
            .and_then(|t| t.active.remove(&id));
        ensure!(removed.is_some(), "No active loop #{id} in this session.");
        Ok(format!("Cancelled loop #{id}."))
    }

    pub(crate) fn due(&self, session: &str) -> bool {
        self.lock()
            .get(session)
            .is_some_and(|t| t.active.values().any(|t| t.due.is_some()))
    }

    pub(crate) fn take(&self, session: &str) -> Option<Note> {
        let mut all = self.lock();
        let timers = all.get_mut(session)?;
        let (id, timer) = timers
            .active
            .iter_mut()
            .filter(|(_, t)| t.due.is_some())
            .min_by_key(|(_, t)| t.due)?;
        timer.due = None;
        let prompt = format!(
            "Scheduled check #{id} (every {}): {}\nRun this check once. If the requested stopping condition is met, call loop_cancel with id {id}.",
            timer.interval, timer.prompt
        );
        Some(Note::from_source(
            "loop",
            NoteSpec::new(id.to_string(), prompt).kind("loop"),
        ))
    }
}

impl Engine {
    pub(crate) fn loop_command(self: &Arc<Self>, session: &str, args: &str) -> Result<String> {
        match args {
            "" | "list" => return Ok(self.loops.list(session)),
            "cancel all" => {
                if let Some(timers) = self.loops.lock().get_mut(session) {
                    timers.active.clear();
                }
                return Ok("Cancelled all loops in this session.".into());
            }
            _ => {}
        }
        if let Some(rest) = args.strip_prefix("cancel ") {
            let id = rest
                .trim()
                .trim_start_matches('#')
                .parse()
                .map_err(|_| anyhow!(USAGE))?;
            return self.loops.cancel(session, id);
        }
        let (interval, every, prompt) = schedule(args)?;
        let stop = CancellationToken::new();
        let id = {
            let mut all = self.loops.lock();
            let timers = all.entry(session.into()).or_default();
            ensure!(
                timers.active.len() < MAX_LOOPS,
                "At most {MAX_LOOPS} loops per session."
            );
            timers.next += 1;
            timers.active.insert(
                timers.next,
                Timer {
                    interval: interval.clone(),
                    prompt: prompt.into(),
                    due: None,
                    _stop: stop.clone().drop_guard(),
                },
            );
            timers.next
        };
        let session = session.to_owned();
        let engine = WeakEngine::new(self);
        let mut clock = tokio::time::interval_at(Instant::now() + every, every);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    _ = clock.tick() => {}
                }
                let Some(engine) = engine.upgrade() else {
                    break;
                };
                let Some(bus) = engine.get_bus(&session).await else {
                    break;
                };
                if !bus.has_input_owner() {
                    continue;
                }
                {
                    let mut all = engine.loops.lock();
                    if stop.is_cancelled() {
                        break;
                    }
                    let Some(timer) = all.get_mut(&session).and_then(|t| t.active.get_mut(&id))
                    else {
                        break;
                    };
                    timer.due.get_or_insert_with(Instant::now);
                }
                engine.schedule(&session);
            }
        });
        Ok(format!(
            "Loop #{id} scheduled every {interval}. First check in {interval}. Cancel with /loop cancel {id}."
        ))
    }
}

struct CancelTool {
    engine: Arc<Engine>,
    descriptor: ToolDescriptor,
}

pub(crate) fn cancel_tool(engine: &Arc<Engine>) -> Arc<dyn Tool> {
    Arc::new(CancelTool {
        engine: engine.clone(),
        descriptor: ToolDescriptor {
            name: "loop_cancel".into(),
            description: "Stop one scheduled loop when the user asks or its requested stopping condition is met.".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "id": { "type": "integer", "minimum": 1 } },
                "required": ["id"],
                "additionalProperties": false
            }),
            category: ToolCategory::Other,
            permission: ToolPermissionSpec { category: ToolCategory::Other, params: vec![] },
            concurrency: Concurrency::Exclusive,
        },
    })
}

#[async_trait::async_trait]
impl Tool for CancelTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }

    async fn run(&self, input: serde_json::Value, ctx: &ToolContext) -> ToolOutput {
        let Some(id) = input["id"].as_u64() else {
            return ToolOutput::error("Expected an integer loop id.");
        };
        match self.engine.loops.cancel(&ctx.session_id, id) {
            Ok(message) => ToolOutput::ok(message),
            Err(error) => ToolOutput::error(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_intervals_are_explicit_and_round_up_to_minutes() {
        for (args, label, seconds) in [
            ("30s check the build", "1m", 60),
            ("check the build every 90 seconds", "2m", 120),
            ("check the build every 2 hours", "2h", 7200),
            ("check the build every 7m", "7m", 420),
            ("1d check the build", "1d", 86400),
        ] {
            let (interval, period, prompt) = schedule(args).unwrap();
            assert_eq!(interval, label);
            assert_eq!(period.as_secs(), seconds);
            assert_eq!(prompt, "check the build");
        }
    }
}
