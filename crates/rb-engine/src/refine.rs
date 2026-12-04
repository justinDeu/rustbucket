//! Cleaning up a dictated transcript with the model.

use crate::Engine;
use anyhow::{Result, anyhow};
use rb_providers::ReasoningEffort;
use rb_schema::transcript::{ContentBlock, Role};

/// Fallback cleanup prompt used when the dictation config supplies none.
/// Conservative: fix transcription, never invent content.
const DEFAULT_REFINE_PROMPT: &str = "You clean up raw speech-to-text transcripts. \
Fix punctuation, capitalization, and obvious transcription errors. Remove filler \
words (um, uh, like) and false starts. Do not add, summarize, or answer anything — \
output only the cleaned transcript text, nothing else.";

impl Engine {
    /// Clean up a raw dictation transcript through the existing provider
    /// interface. Builds `provider`/`model` from the registry exactly like a
    /// normal turn (API key resolved from the registry — no dictation-specific
    /// env vars or duplicate HTTP client) and runs a single, tool-free,
    /// thinking-off completion. Returns the cleaned text.
    pub async fn refine_dictation(
        &self,
        text: &str,
        provider: &str,
        model: &str,
        prompt: &str,
        temperature: Option<f32>,
    ) -> Result<String> {
        use futures_util::StreamExt;
        use rb_providers::{ProviderEvent, ProviderMessage, ProviderRequest, SystemBlock};

        let system = if prompt.trim().is_empty() {
            DEFAULT_REFINE_PROMPT
        } else {
            prompt
        };

        let provider_impl = {
            let settings = self.settings.get().await;
            let providers = self.providers.registry().await;
            self.providers
                .build(&providers, provider, model, &settings)?
        };

        let request = ProviderRequest {
            model: model.to_string(),
            system: vec![SystemBlock {
                text: system.to_string(),
                cache: false,
            }],
            messages: vec![ProviderMessage {
                role: Role::User,
                content: vec![ContentBlock::Text {
                    text: text.to_string(),
                }],
            }],
            max_tokens: Some(4096),
            temperature: Some(temperature.unwrap_or(0.1)),
            reasoning_effort: ReasoningEffort::Off,
            ..Default::default()
        };

        let mut stream = provider_impl.send(request).await?;
        let mut out = String::new();
        while let Some(event) = stream.next().await {
            match event? {
                ProviderEvent::TextDelta { text } => out.push_str(&text),
                ProviderEvent::MessageStop { .. } => break,
                _ => {}
            }
        }

        let out = out.trim().to_string();
        if out.is_empty() {
            return Err(anyhow!("refine produced no text"));
        }
        Ok(out)
    }
}
