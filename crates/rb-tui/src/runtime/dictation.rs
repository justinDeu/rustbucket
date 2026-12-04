//! Native dictation (speech-to-text) — runtime handlers.
//!
//! Toggle / hold-to-talk gestures, the capture -> STT -> refine pipeline
//! plumbing, and the `/dictation` builtin slash command.

use super::*;
use crate::dictation::{DictationEvent, DictationPhase};

impl TuiRuntime {
    /// True while a dictation pipeline phase is active (Recording /
    /// Transcribing / Refining). Drives the indicator animation tick.
    pub(crate) fn dictation_active(&self) -> bool {
        self.lua
            .registries
            .dictation
            .lock()
            .map(|r| r.phase().is_active())
            .unwrap_or(false)
    }

    /// Spinner glyph for the current animation frame: the one spinner clock
    /// (`rb.opt.ui.spinner`), whose tick in `run_loop` wakes at its interval.
    pub(crate) fn dictation_spinner(&self) -> String {
        self.spinner_frame()
    }

    /// Sync the registry phase (best-effort; a poisoned lock is ignored).
    pub(crate) fn set_dictation_phase(&mut self, phase: DictationPhase) {
        if let Ok(mut reg) = self.lua.registries.dictation.lock() {
            reg.set_phase(phase);
        }
    }

    fn set_dictation_error(&mut self, msg: String) {
        if let Ok(mut reg) = self.lua.registries.dictation.lock() {
            reg.set_error(msg);
        }
    }

    /// Build the `(ctx) -> string` prompt context for function-shaped prompts.
    fn dictation_ctx(&self, eff: &crate::dictation::config::EffectiveConfig) -> serde_json::Value {
        serde_json::to_value(crate::dictation::DictationCtx {
            working_dir: self.snapshot.working_dir.clone(),
            provider: self.snapshot.provider.current.clone(),
            model: self.snapshot.model.current.clone(),
            language: Some(eff.stt.whisper_cpp.language.clone()),
            transcript_excerpt: None,
        })
        .unwrap_or_default()
    }

    /// Take the live capture handle, clearing the max-duration deadline with
    /// it. All paths that end a recording go through here so the deadline
    /// can't fire against a capture that no longer exists.
    pub(crate) fn take_dictation_capture(
        &mut self,
    ) -> Option<crate::dictation::capture::CaptureHandle> {
        self.dictation_capture_deadline = None;
        self.dictation_capture.take()
    }

    /// A fresh temp WAV path for a recording.
    fn dictation_wav_path() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "rustbucket-dictation-{}-{}.wav",
            std::process::id(),
            n
        ))
    }

    /// Tap-to-start / tap-to-send toggle. Idle→record; Recording→stop +
    /// transcribe (+ refine) + insert; busy phases are ignored.
    pub(crate) async fn handle_dictation_toggle(&mut self) -> Result<LoopControl> {
        use rb_ipc::TranscriptMessage;

        let (enabled, phase) = {
            let reg = self
                .lua
                .registries
                .dictation
                .lock()
                .map_err(|e| anyhow!("{e}"))?;
            (reg.is_enabled(), reg.phase())
        };

        if !enabled {
            self.snapshot
                .transcript
                .messages
                .push(TranscriptMessage::system_text(
                    "dictation is disabled — run `/dictation on` or call rb.dictation.enable()",
                ));
            return Ok(LoopControl::Continue);
        }

        match phase {
            DictationPhase::Recording => self.dictation_stop_and_transcribe().await,
            DictationPhase::Idle | DictationPhase::Error => {
                self.dictation_start_recording(true).await
            }
            // Already transcribing/refining: the pipeline is busy and will
            // surface its result (or error) momentarily — ignore the tap.
            DictationPhase::Transcribing | DictationPhase::Refining => Ok(LoopControl::Continue),
        }
    }

    /// Hold-to-talk, detected from the key-repeat stream (terminals/tmux report
    /// a held key as repeated `Press` events and deliver no release event). The
    /// first press arms the gesture; a repeat confirms a hold and starts
    /// recording; when the presses stop for `tap_threshold_ms` (the silence
    /// gap, handled by [`Self::resolve_dictation_hold`] from the event loop) the
    /// key was released — a hold stops + transcribes, a lone press (no repeat)
    /// types the key. A real `Release` event, if the terminal sends one,
    /// resolves immediately. Returns `true` when the key was consumed.
    ///
    /// Called for every key kind *before* the press-only filter in the loop.
    pub(crate) async fn maybe_handle_dictation_hold(&mut self, key: KeyEvent) -> Result<bool> {
        let (enabled, hold_mode, hold_key, _gap_ms, requires_empty) = {
            let Ok(reg) = self.lua.registries.dictation.lock() else {
                return Ok(false);
            };
            let cfg = reg.config();
            (
                reg.is_enabled(),
                cfg.mode == "hold",
                cfg.hold_key.clone(),
                cfg.tap_threshold_ms,
                cfg.hold_requires_empty_input,
            )
        };
        if !enabled || !hold_mode || !hold_key_matches(&key.code, &hold_key) {
            return Ok(false);
        }

        // A genuine key-release (kitty-capable terminals only) ends the gesture
        // immediately.
        if key.kind == KeyEventKind::Release {
            if self.dictation_hold_since.is_some() {
                self.resolve_dictation_hold().await?;
                return Ok(true);
            }
            return Ok(false);
        }

        let now = Instant::now();

        if self.dictation_hold_since.is_none() {
            // First press of a potential hold. Only engage from an empty input
            // (if required) so the key types normally once there's text, and
            // only from a resting phase.
            if requires_empty
                && !(self.surface.mode == "insert" && self.surface.input.text.is_empty())
            {
                return Ok(false);
            }
            let phase = self
                .lua
                .registries
                .dictation
                .lock()
                .map(|r| r.phase())
                .unwrap_or(DictationPhase::Idle);
            if !matches!(phase, DictationPhase::Idle | DictationPhase::Error) {
                return Ok(false);
            }
            // Start capturing immediately (no leading speech lost). Whether this
            // becomes a transcription or a typed key is decided on release: if
            // the key auto-repeats (held past the initial delay) it's a hold; a
            // lone press with no repeat is a tap (see resolve_dictation_hold).
            self.dictation_hold_since = Some(now);
            self.dictation_hold_last_press = Some(now);
            self.dictation_hold_repeating = false;
            self.dictation_start_recording(false).await?;
            return Ok(true);
        }

        // Subsequent press = the first/next auto-repeat => the key is held.
        // Confirm the hold and extend the (now short) silence-gap window.
        self.dictation_hold_last_press = Some(now);
        self.dictation_hold_repeating = true;
        Ok(true)
    }

    /// Resolve a hold-to-talk gesture once the key-repeat stream goes silent (or
    /// a real release arrives). If the key auto-repeated it was a deliberate
    /// hold => stop + transcribe; a lone press that never repeated was a tap =>
    /// discard the brief capture and type the key literally.
    pub(crate) async fn resolve_dictation_hold(&mut self) -> Result<()> {
        if self.dictation_hold_since.take().is_none() {
            return Ok(());
        }
        self.dictation_hold_last_press = None;
        let was_hold = self.dictation_hold_repeating;
        self.dictation_hold_repeating = false;

        if was_hold {
            self.dictation_stop_and_transcribe().await?;
        } else {
            // Tap: discard the brief capture and type the key literally.
            if let Some(handle) = self.take_dictation_capture() {
                let wav = handle.wav_path().to_path_buf();
                handle.abort().await;
                crate::dictation::cleanup_temp_file(&wav);
            }
            self.set_dictation_phase(DictationPhase::Idle);
            let hold_key = self
                .lua
                .registries
                .dictation
                .lock()
                .ok()
                .map(|r| r.config().hold_key.clone());
            if let Some(c) = hold_key.as_deref().and_then(hold_key_char) {
                let cursor = self.surface.input.cursor;
                self.surface.input.text.insert(cursor, c);
                self.surface.input.cursor = cursor + c.len_utf8();
                self.surface.autocomplete_selected = 0;
            }
        }
        Ok(())
    }

    /// The recording hit the `max_seconds` cap. ffmpeg has already stopped on
    /// its own (`-t`), so stop + transcribe what was captured rather than
    /// leaving the phase wedged in Recording. Any in-progress hold gesture is
    /// over: its recording is being finalized here, so clear the hold state
    /// before it can resolve against a capture that no longer exists.
    pub(crate) async fn resolve_dictation_capture_deadline(&mut self) -> Result<()> {
        self.dictation_hold_since = None;
        self.dictation_hold_last_press = None;
        self.dictation_hold_repeating = false;
        if self.dictation_capture.is_some() {
            self.dictation_stop_and_transcribe().await?;
        } else {
            self.dictation_capture_deadline = None;
        }
        Ok(())
    }

    /// Start recording: effective capture config → temp WAV → ffmpeg capture.
    /// `probe` runs an advisory ~500ms mic check first (good for toggle); pass
    /// `false` for hold-to-talk so capture starts immediately on key-down and
    /// no leading speech is lost.
    async fn dictation_start_recording(&mut self, probe: bool) -> Result<LoopControl> {
        anyhow::ensure!(
            !self.lua_ui.isolated,
            "dictation capture is unavailable in an isolated UI"
        );
        use rb_ipc::TranscriptMessage;

        let eff = {
            let reg = self
                .lua
                .registries
                .dictation
                .lock()
                .map_err(|e| anyhow!("{e}"))?;
            reg.effective()
        };

        // Fail fast for the default whisper-cpp path so the user doesn't record
        // then lose the audio to a missing binary/model. Other engines build
        // (and may error) at stop time.
        if eff.stt.engine == "whisper-cpp"
            && let Err(e) = crate::dictation::setup::require_whisper_cpp(Some(&eff.stt.whisper_cpp))
        {
            self.set_dictation_error(format!("{e}"));
            return Ok(LoopControl::Continue);
        }

        let wav = Self::dictation_wav_path();

        // Advisory mic probe: short, best-effort, never blocks recording.
        // Failures (no ffmpeg / no device, e.g. headless/CI) are swallowed.
        if probe {
            let muted = tokio::time::timeout(
                Duration::from_millis(500),
                crate::dictation::capture::probe_mic(&eff.capture, 0.25),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .map(|s| s.muted)
            .unwrap_or(false);
            if muted {
                self.snapshot
                    .transcript
                    .messages
                    .push(TranscriptMessage::system_text(
                        "dictation: mic appears muted — check input volume",
                    ));
            }
        }

        match crate::dictation::capture::start_capture(&eff.capture, &wav) {
            Ok(handle) => {
                self.dictation_capture = Some(handle);
                // Mirror the ffmpeg-side `-t` cap in the event loop: ffmpeg
                // stops itself at max_seconds; a couple seconds later this
                // deadline stops + transcribes so the Recording phase can't
                // wedge waiting for a toggle/release that never comes.
                self.dictation_capture_deadline = (eff.capture.max_seconds > 0).then(|| {
                    Instant::now()
                        + Duration::from_secs(eff.capture.max_seconds)
                        + Duration::from_secs(2)
                });
                self.set_dictation_phase(DictationPhase::Recording);
            }
            Err(e) => {
                self.set_dictation_error(format!("could not start recording: {e}"));
            }
        }
        Ok(LoopControl::Continue)
    }

    /// Stop the recording, finalize the WAV, then run the transcribe → refine
    /// pipeline in a spawned task. Prompts are resolved here (Lua functions
    /// evaluated on the runtime thread) so the background task touches no Lua.
    async fn dictation_stop_and_transcribe(&mut self) -> Result<LoopControl> {
        use rb_ipc::TranscriptMessage;

        // Finalize the WAV (ffmpeg flushes + updates chunk sizes on stop).
        let wav = match self.take_dictation_capture() {
            Some(handle) => match handle.stop().await {
                Ok(p) => p,
                Err(e) => {
                    self.set_dictation_error(format!("could not finalize recording: {e}"));
                    return Ok(LoopControl::Continue);
                }
            },
            None => {
                // No active capture despite the Recording phase — recover.
                self.set_dictation_phase(DictationPhase::Idle);
                return Ok(LoopControl::Continue);
            }
        };

        let eff = {
            let reg = self
                .lua
                .registries
                .dictation
                .lock()
                .map_err(|e| anyhow!("{e}"))?;
            reg.effective()
        };

        // Resolve prompts. Errors fall back to no prompt rather than aborting —
        // a broken dynamic prompt shouldn't discard the recording.
        let ctx = self.dictation_ctx(&eff);
        let stt_prompt = eff
            .stt
            .whisper_cpp
            .prompt
            .resolve(|id| self.lua.call_string_callback(id, ctx.clone()))
            .ok()
            .flatten();

        let stt = match crate::dictation::build_stt_engine(&eff) {
            Ok(e) => e,
            Err(e) => {
                crate::dictation::cleanup_temp_file(&wav);
                self.set_dictation_error(format!("dictation engine not ready: {e}"));
                return Ok(LoopControl::Continue);
            }
        };

        // Refine runs in the DAEMON through the existing provider interface
        // (no client-side LLM call / duplicate HTTP client). Resolve the
        // provider/model/prompt now and stash them; the transcript handler
        // fires the IPC once STT returns. Refine is skipped (raw transcript
        // inserted) when disabled or misconfigured.
        self.dictation_refine = if eff.refine.enabled {
            match (eff.refine.provider.clone(), eff.refine.model.clone()) {
                (Some(provider), Some(model)) => {
                    let prompt = eff
                        .refine
                        .prompt
                        .resolve(|id| self.lua.call_string_callback(id, ctx.clone()))
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    Some(crate::dictation::DictationRefineParams {
                        provider,
                        model,
                        prompt,
                        temperature: eff.refine.temperature,
                    })
                }
                _ => {
                    self.snapshot
                        .transcript
                        .messages
                        .push(TranscriptMessage::system_text(
                            "dictation: refine enabled but provider/model unset; inserting raw transcript".to_string(),
                        ));
                    None
                }
            }
        } else {
            None
        };

        self.set_dictation_phase(DictationPhase::Transcribing);
        let tx = self.dictation_tx.clone();
        let handle = crate::dictation::spawn_pipeline(tx, stt, wav, stt_prompt);
        self.dictation_pipeline = Some(handle);
        Ok(LoopControl::Continue)
    }

    /// Insert dictated text at the input cursor (unicode-safe; no char-typing,
    /// focus hacks, or ASCII normalization).
    pub(crate) fn insert_dictation_text(&mut self, text: &str) {
        let (new_text, new_cursor) = crate::dictation::insert::insert_at_cursor(
            &self.surface.input.text,
            self.surface.input.cursor,
            text,
        );
        self.surface.input.text = new_text;
        self.surface.input.cursor = new_cursor;
    }

    /// Handle a pipeline event from the background STT task.
    pub(crate) async fn handle_dictation_event(
        &mut self,
        ev: DictationEvent,
    ) -> Result<LoopControl> {
        use rb_ipc::TranscriptMessage;
        match ev {
            DictationEvent::PhaseChanged(phase) => {
                self.set_dictation_phase(phase);
            }
            DictationEvent::TextReady(text) => {
                self.dictation_pipeline = None;
                // If refine is configured, hand the raw transcript to the
                // daemon for cleanup and wait for `DictationRefined`. Otherwise
                // insert the raw transcript now.
                if let Some(params) = self.dictation_refine.take() {
                    self.set_dictation_phase(DictationPhase::Refining);
                    let sent = self
                        .client
                        .send(ClientRequest::RefineDictation {
                            text: text.clone(),
                            provider: params.provider,
                            model: params.model,
                            prompt: params.prompt,
                            temperature: params.temperature,
                        })
                        .await;
                    if let Err(e) = sent {
                        // Couldn't reach the daemon — insert the raw transcript
                        // (as the no-refine path does) so the user's words
                        // aren't lost, and report the failure.
                        self.insert_dictation_text(&text);
                        self.set_dictation_error(format!("dictation refine send failed: {e}"));
                    }
                } else {
                    self.insert_dictation_text(&text);
                    self.set_dictation_phase(DictationPhase::Idle);
                }
            }
            DictationEvent::Error(msg) => {
                self.dictation_pipeline = None;
                self.dictation_refine = None;
                self.set_dictation_error(msg.clone());
                self.snapshot
                    .transcript
                    .messages
                    .push(TranscriptMessage::system_text(format!("dictation: {msg}")));
            }
        }
        Ok(LoopControl::Continue)
    }

    /// Abort a recording in flight and return the pipeline to idle. The
    /// `dictation.cancel` action, which `/dictation off` runs after it turns
    /// dictation off.
    pub(crate) async fn cancel_dictation(&mut self) {
        if let Some(handle) = self.take_dictation_capture() {
            let wav = handle.wav_path().to_path_buf();
            handle.abort().await;
            crate::dictation::cleanup_temp_file(&wav);
        }
        self.set_dictation_phase(DictationPhase::Idle);
    }
}
