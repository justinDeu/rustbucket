//! The pieces every driver shares for
//! [`ProviderRequest::response_format`](crate::ProviderRequest::response_format):
//! remembering an endpoint's refusal, recognizing the refusal in an error,
//! and the JSON-schema subset each wire takes.

use crate::error::ProviderError;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

/// Remembers, for the provider's life, that the endpoint rejected the
/// response-format parameter. One per driver instance, and the daemon holds
/// its drivers for its life, so one refusal covers every later request.
#[derive(Debug, Default)]
pub struct FormatGate {
    rejected: AtomicBool,
}

impl Clone for FormatGate {
    fn clone(&self) -> Self {
        // A clone of the driver keeps what the endpoint taught it.
        Self {
            rejected: AtomicBool::new(self.rejected()),
        }
    }
}

impl FormatGate {
    /// Whether a request should leave the response-format parameter out.
    pub fn rejected(&self) -> bool {
        self.rejected.load(Ordering::Relaxed)
    }

    /// Mark the endpoint's refusal. Returns `true` when this call is the one
    /// that flipped it, so the caller logs the change once.
    pub fn mark_rejected(&self) -> bool {
        !self.rejected.swap(true, Ordering::Relaxed)
    }
}

/// Whether `error` is the endpoint's `400` refusal of the response-format
/// parameter: a bad request whose text names the parameter (`needles`) or
/// the format itself. Anything else — a schema the wire rejects as invalid,
/// a rate limit, a transport failure — is left alone.
pub fn rejected_response_format(error: &ProviderError, needles: &[&str]) -> bool {
    error.status == Some(400) && needles.iter().any(|needle| error.message.contains(needle))
}

/// The schema an Anthropic request sends: the same schema with the keywords
/// the Messages API does not take removed, everywhere they appear. Anthropic
/// supports the structural keywords (types, properties, required, enum,
/// const, anyOf, allOf, $ref) but not the constraint keywords — string
/// lengths and patterns, numeric bounds, array and object counts. Dropping
/// them sends a schema the API accepts; the caller's own validation of the
/// reply is what still enforces them.
pub fn anthropic_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter(|(key, _)| !UNSUPPORTED_KEYWORDS.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), anthropic_schema(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(anthropic_schema).collect()),
        other => other.clone(),
    }
}

/// The JSON-schema keywords Anthropic's structured outputs reject. Numeric
/// bounds, string lengths and patterns, and array and object size limits.
const UNSUPPORTED_KEYWORDS: &[&str] = &[
    // Numbers: minimum, maximum, exclusiveMinimum, exclusiveMaximum, multipleOf.
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    // Strings: minLength, maxLength, pattern.
    "minLength",
    "maxLength",
    "pattern",
    // Arrays: minItems, maxItems, uniqueItems.
    "minItems",
    "maxItems",
    "uniqueItems",
    // Objects: minProperties, maxProperties.
    "minProperties",
    "maxProperties",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gate_flips_once() {
        let gate = FormatGate::default();
        assert!(!gate.rejected());
        assert!(gate.mark_rejected(), "the first call flips it");
        assert!(!gate.mark_rejected(), "later calls do not");
        assert!(gate.rejected());
    }

    #[test]
    fn only_a_400_that_names_the_parameter_counts() {
        let error = ProviderError::from_status(
            "test",
            reqwest::StatusCode::BAD_REQUEST,
            &Default::default(),
            r#"{"error":{"message":"Unsupported parameter: 'response_format'"}}"#,
        );
        assert!(rejected_response_format(
            &error,
            &["response_format", "json_schema"]
        ));
        // A different parameter, or a different status, is not the refusal.
        assert!(!rejected_response_format(&error, &["output_config"]));
        let unavailable = ProviderError::from_status(
            "test",
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            &Default::default(),
            r#"{"error":{"message":"response_format: unavailable"}}"#,
        );
        assert!(!rejected_response_format(
            &unavailable,
            &["response_format"]
        ));
    }

    #[test]
    fn anthropic_schema_drops_the_unsupported_keywords_everywhere() {
        let schema = serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["decision", "reason"],
            "properties": {
                "decision": {"type": "string", "enum": ["allow", "deny", "defer"]},
                "reason": {"type": "string", "maxLength": 300},
                "count": {"type": "integer", "minimum": 1, "maximum": 9},
                "steps": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                    "minItems": 1
                }
            }
        });
        assert_eq!(
            anthropic_schema(&schema),
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["decision", "reason"],
                "properties": {
                    "decision": {"type": "string", "enum": ["allow", "deny", "defer"]},
                    "reason": {"type": "string"},
                    "count": {"type": "integer"},
                    "steps": {"type": "array", "items": {"type": "string"}}
                }
            })
        );
    }
}
