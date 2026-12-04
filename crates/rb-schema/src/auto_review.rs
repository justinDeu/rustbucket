//! Configuration for the optional model-backed permission reviewer.
use crate::model::ReasoningEffort;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoReviewConfig {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub policy: String,
    pub trusted_environment: Vec<String>,
    pub timeout_ms: u32,
    pub max_input_bytes: usize,
    pub max_output_tokens: u32,
    pub max_response_bytes: usize,
    pub max_consecutive_denials: u32,
    pub max_total_denials: u32,
    pub max_provider_failures: u32,
    /// How many of the session's latest tool calls (name and a capped
    /// argument summary, no results) join the review payload. Zero keeps
    /// them out.
    pub recent_calls: u32,
    /// How much reasoning the reviewer's model does before its verdict.
    /// `low` is the shipped default; `off` asks for none, which answers
    /// several times faster where the provider allows turning thinking
    /// off, at some verdict quality.
    #[serde(deserialize_with = "reviewer_effort")]
    pub effort: ReasoningEffort,
}

impl Default for AutoReviewConfig {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            policy: "Routine development in the workspace is authorized by default: builds, tests, local git, file changes, package metadata reads. Deny destructive or external actions the intent does not cover. Defer only when an irreversible or external action may or may not be intended.".into(),
            trusted_environment: Vec::new(),
            timeout_ms: 8_000,
            max_input_bytes: 65_536,
            max_output_tokens: 512,
            max_response_bytes: 4_096,
            max_consecutive_denials: 3,
            max_total_denials: 20,
            max_provider_failures: 3,
            recent_calls: 12,
            effort: ReasoningEffort::Low,
        }
    }
}

/// The error text for an invalid `effort`, naming the valid levels.
pub const EFFORT_ERROR: &str = "effort must be one of off, low, medium, high";

/// Parse a reviewer effort level: the four levels a yes/no verdict has use
/// for. The levels above `high` exist for open-ended agent work, not a
/// tool-less review, so they are not reviewer efforts.
pub fn parse_effort(name: &str) -> Option<ReasoningEffort> {
    match ReasoningEffort::parse(name) {
        Some(
            level @ (ReasoningEffort::Off
            | ReasoningEffort::Low
            | ReasoningEffort::Medium
            | ReasoningEffort::High),
        ) => Some(level),
        _ => None,
    }
}

fn reviewer_effort<'de, D>(deserializer: D) -> Result<ReasoningEffort, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let name = String::deserialize(deserializer)?;
    parse_effort(&name).ok_or_else(|| serde::de::Error::custom(EFFORT_ERROR))
}

impl AutoReviewConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [("provider", &self.provider), ("model", &self.model)] {
            if value.as_ref().is_some_and(|s| s.trim().is_empty()) {
                return Err(format!("{name} must not be empty"));
            }
        }
        if self.policy.trim().is_empty() || self.policy.len() > 16_384 {
            return Err("policy must be nonempty and at most 16384 bytes".into());
        }
        if self.trusted_environment.len() > 64
            || self
                .trusted_environment
                .iter()
                .any(|s| s.trim().is_empty() || s.len() > 1024)
        {
            return Err(
                "trusted_environment must have at most 64 nonempty entries of at most 1024 bytes"
                    .into(),
            );
        }
        for (name, value, min, max) in [
            ("timeout_ms", self.timeout_ms as usize, 100, 120_000),
            ("max_input_bytes", self.max_input_bytes, 1024, 262_144),
            (
                "max_output_tokens",
                self.max_output_tokens as usize,
                64,
                8192,
            ),
            ("max_response_bytes", self.max_response_bytes, 256, 32_768),
            (
                "max_consecutive_denials",
                self.max_consecutive_denials as usize,
                1,
                20,
            ),
            ("max_total_denials", self.max_total_denials as usize, 1, 100),
            (
                "max_provider_failures",
                self.max_provider_failures as usize,
                1,
                10,
            ),
            ("recent_calls", self.recent_calls as usize, 0, 50),
        ] {
            if !(min..=max).contains(&value) {
                return Err(format!("{name} must be between {min} and {max}"));
            }
        }
        if parse_effort(self.effort.as_str()).is_none() {
            return Err(EFFORT_ERROR.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_and_invalid_values() {
        let config: AutoReviewConfig = serde_json::from_str("{}").unwrap();
        config.validate().unwrap();
        for invalid in [
            serde_json::json!({"provider":""}),
            serde_json::json!({"model":"  "}),
            serde_json::json!({"policy":""}),
            serde_json::json!({"trusted_environment":[""]}),
            serde_json::json!({"timeout_ms":99}),
            serde_json::json!({"max_input_bytes":1023}),
            serde_json::json!({"max_output_tokens":63}),
            serde_json::json!({"max_response_bytes":255}),
            serde_json::json!({"max_consecutive_denials":0}),
            serde_json::json!({"max_total_denials":101}),
            serde_json::json!({"max_provider_failures":11}),
            serde_json::json!({"recent_calls":51}),
        ] {
            let mut value = serde_json::to_value(&config).unwrap();
            value
                .as_object_mut()
                .unwrap()
                .extend(invalid.as_object().unwrap().clone());
            assert!(
                serde_json::from_value::<AutoReviewConfig>(value)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        assert!(serde_json::from_str::<AutoReviewConfig>("{\"api_key\":\"secret\"}").is_err());
    }

    #[test]
    fn effort_defaults_to_low_and_parses_the_four_levels() {
        let config: AutoReviewConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.effort, ReasoningEffort::Low);
        for level in ["off", "low", "medium", "high"] {
            let config: AutoReviewConfig =
                serde_json::from_str(&format!("{{\"effort\":\"{level}\"}}")).unwrap();
            assert_eq!(config.effort.as_str(), level);
            assert_eq!(
                serde_json::to_value(&config).unwrap()["effort"].as_str(),
                Some(level)
            );
            config.validate().unwrap();
        }
        for invalid in ["typo", "", "xhigh", "max"] {
            let error = serde_json::from_value::<AutoReviewConfig>(serde_json::json!({
                "effort": invalid
            }))
            .unwrap_err()
            .to_string();
            assert!(error.contains(EFFORT_ERROR), "{invalid}: {error}");
        }
        // A value of another type is a type error.
        assert!(
            serde_json::from_value::<AutoReviewConfig>(serde_json::json!({"effort": 4})).is_err()
        );
        // A level above `high` parses as an effort but is not a reviewer
        // effort: rejected on load and by validate.
        let config = AutoReviewConfig {
            effort: ReasoningEffort::Xhigh,
            ..Default::default()
        };
        assert_eq!(config.validate().unwrap_err(), EFFORT_ERROR);
    }
}
