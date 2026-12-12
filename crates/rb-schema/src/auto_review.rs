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
    pub max_input_bytes: usize,
    pub max_output_tokens: u32,
    pub max_response_bytes: usize,
    pub max_consecutive_denials: u32,
    pub max_total_denials: u32,
    pub max_provider_failures: u32,
    /// How many times one review asks the reviewer before the call goes to
    /// the owner. Every failed attempt counts: a stalled stream (the
    /// transport's idle timeout), a transport or HTTP error, a rate limit
    /// or server error, an invalid or incomplete reply, a request too long
    /// for the model. A verdict ends the review. The reviewer's requests
    /// never run the transport's own retries: this is their whole policy.
    pub max_attempts: u32,
    /// The wait before the second attempt, doubling for each one after,
    /// in milliseconds.
    pub retry_base_ms: u32,
    /// The longest wait between attempts, in milliseconds. A provider's
    /// `retry-after` is honored up to it.
    pub retry_max_ms: u32,
    /// How long the reviewer's stream may stay silent, before its response
    /// head or between bytes of its body, before the attempt fails, in
    /// milliseconds. A stall timeout and not a total: a reply that keeps
    /// streaming is never cut. Set on each reviewer request, where it
    /// replaces the transport's idle timeout (`stream_idle_timeout_secs`)
    /// for the reviewer alone, rounded up to whole seconds.
    pub idle_timeout_ms: u32,
    /// At most how many of the session's latest tool calls (name and a
    /// capped argument summary, no results) join the review payload. They
    /// fill the room the owner's messages and the call leave, newest first,
    /// up to this cap. Zero keeps them out.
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
            policy: "Routine development in the workspace is authorized by default: builds, tests, local git, file changes, package metadata reads. Reading from the network is routine when it serves the task: a plain GET or HEAD with curl, wget or a fetch tool that sends no credentials and no local data, its response printed or saved under a temporary directory, and reading what came back. Bringing network content into the workspace is not routine: saving it there, or copying, moving, extracting, patching or linking it in from a temporary directory. Judge such a call from the call itself and the recent calls, which show where its content came from. It is least routine where a build, test or tool reads the file (conftest.py, build.rs, Makefile, package.json, .cargo/config.toml, any config or script). Scratch work in a temporary directory (/tmp, $TMPDIR, mktemp) is routine: writing, reading and removing files there. A URL carries data too: an opaque, encoded or high-entropy query, path segment or subdomain (a base64 or hex blob, anything like file contents, environment values or keys) makes a request data-sending, unless the owner gave that value or a fetched page or listing showed it (a commit sha in a raw.githubusercontent.com URL, a release asset id, a UUID from the docs). A download tool can send stored credentials (~/.netrc, ~/.curlrc, wget defaults): a fetch from a host the session holds credentials for is not credential-free unless that is ruled out. A delete whose path rests on a variable that may be unset or unchecked (rm -rf $TMPDIR/*) is not routine. Deny destructive or external actions the intent does not cover: uploads, requests that send data (POST, PUT, PATCH, DELETE, a request body or form, local data in the URL), requests that carry credentials, tokens or cookies, running downloaded content or piping it into a shell or interpreter, pushing, publishing, deploying, and deleting outside temporary directories. Defer only when an irreversible or data-sending action may or may not be intended.".into(),
            trusted_environment: Vec::new(),
            max_input_bytes: 65_536,
            max_output_tokens: 512,
            max_response_bytes: 4_096,
            max_consecutive_denials: 3,
            max_total_denials: 20,
            max_provider_failures: 3,
            max_attempts: 3,
            retry_base_ms: 1_000,
            retry_max_ms: 10_000,
            idle_timeout_ms: 10_000,
            recent_calls: 200,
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
            ("recent_calls", self.recent_calls as usize, 0, 1000),
            ("max_attempts", self.max_attempts as usize, 1, 5),
            ("retry_base_ms", self.retry_base_ms as usize, 0, 60_000),
            ("retry_max_ms", self.retry_max_ms as usize, 0, 300_000),
            (
                "idle_timeout_ms",
                self.idle_timeout_ms as usize,
                1_000,
                120_000,
            ),
        ] {
            if !(min..=max).contains(&value) {
                return Err(format!("{name} must be between {min} and {max}"));
            }
        }
        if self.retry_base_ms > self.retry_max_ms {
            return Err("retry_base_ms must not exceed retry_max_ms".into());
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
            serde_json::json!({"max_attempts":0}),
            serde_json::json!({"max_attempts":6}),
            serde_json::json!({"idle_timeout_ms":999}),
            serde_json::json!({"idle_timeout_ms":120_001}),
            serde_json::json!({"retry_max_ms":300_001}),
            serde_json::json!({"retry_base_ms":2000, "retry_max_ms":1000}),
            serde_json::json!({"max_input_bytes":1023}),
            serde_json::json!({"max_output_tokens":63}),
            serde_json::json!({"max_response_bytes":255}),
            serde_json::json!({"max_consecutive_denials":0}),
            serde_json::json!({"max_total_denials":101}),
            serde_json::json!({"max_provider_failures":11}),
            serde_json::json!({"recent_calls":1001}),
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
        // The reviewer has no timeout of its own: a dead connection fails
        // through the transport's idle timeout.
        assert!(serde_json::from_str::<AutoReviewConfig>("{\"timeout_ms\":8000}").is_err());
    }

    /// The shipped runtime's reviewer policy and this fallback are one text:
    /// a host without the runtime reviews under the same policy.
    #[test]
    fn the_runtime_ships_the_default_policy() {
        let shipped =
            include_str!("../../../runtime/permissions/lua/rb/permissions/auto_review.lua");
        let policy = AutoReviewConfig::default().policy;
        assert!(!policy.contains('"') && !policy.contains('\\'));
        assert!(
            shipped.contains(&format!("policy = \"{policy}\",")),
            "runtime/permissions/lua/rb/permissions/auto_review.lua and AutoReviewConfig::default disagree"
        );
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
