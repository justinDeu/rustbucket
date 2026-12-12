//! Local validation for headless answers. The schema goes in the user's
//! message so a resumed session can change it without mutating its system prompt.

use rb_agent::agents::{MAX_OUTPUT_SCHEMA_BYTES, MAX_RESULT_BYTES, check_result};
use rb_ipc::stream::{FailureKind, ResultSubtype, TurnResult};
use serde_json::Value;
use std::io::Read;
use std::path::Path;

pub(super) struct OutputSchema(Value);

impl OutputSchema {
    pub(super) fn read(path: &Path) -> Result<Self, String> {
        let error = |message: String| format!("--output-schema {}: {message}", path.display());
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| {
                file.take(MAX_OUTPUT_SCHEMA_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
            })
            .map_err(|e| error(e.to_string()))?;
        if bytes.len() > MAX_OUTPUT_SCHEMA_BYTES {
            return Err(error(format!(
                "file exceeds {MAX_OUTPUT_SCHEMA_BYTES} bytes"
            )));
        }
        let schema = serde_json::from_slice(&bytes).map_err(|e| error(e.to_string()))?;
        rb_tools::schema_check::check_output_schema(&schema).map_err(error)?;
        Ok(Self(schema))
    }

    pub(super) fn instruct(&self, text: &mut String) {
        use std::fmt::Write;
        let _ = write!(
            text,
            "\n\nReturn only a JSON value matching this schema as the final answer. \
            Omit Markdown fences and surrounding prose.\n{}",
            self.0
        );
    }

    fn parse(&self, answer: &str) -> Result<Value, String> {
        if answer.len() > MAX_RESULT_BYTES {
            return Err(format!("answer exceeds {MAX_RESULT_BYTES} bytes"));
        }
        let value = serde_json::from_str(answer).map_err(|e| format!("expected JSON: {e}"))?;
        check_result(&self.0, &value)?;
        Ok(value)
    }

    pub(super) fn validate(&self, result: &mut TurnResult) {
        if result.subtype != ResultSubtype::Success {
            return;
        }
        match self.parse(&result.result) {
            Ok(value) => {
                result.result = value.to_string();
                result.structured_output = Some(value);
            }
            Err(reason) => {
                result.subtype = ResultSubtype::Error;
                result.failure_kind = Some(FailureKind::InvalidOutput);
                result.error = Some(format!("invalid structured output: {reason}"));
                result.is_error = true;
                result.structured_output = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn checks_the_entire_answer_but_leaves_provider_errors_alone() {
        let schema = OutputSchema(
            json!({"type":"object", "required":["ok"],"properties":{"ok":{"type":"boolean"}}}),
        );
        for answer in [
            "",
            "```json\n{}\n```",
            "{}",
            r#"{"ok":"true"}"#,
            r#"{"ok":true} trailing"#,
        ] {
            let mut result = TurnResult::succeeded(answer);
            schema.validate(&mut result);
            assert_eq!(result.failure_kind, Some(FailureKind::InvalidOutput));
            assert!(result.structured_output.is_none());
        }
        let mut failed = TurnResult::failed(FailureKind::AuthError, "sign in");
        let original = failed.clone();
        schema.validate(&mut failed);
        assert_eq!(failed, original);
        assert!(schema.parse(&" ".repeat(MAX_RESULT_BYTES + 1)).is_err());
    }

    #[test]
    fn rejects_overlarge_schema_files_and_unsupported_constraints() {
        let dir = rb_testing::TestDir::new();
        let path = dir.join("format.json");
        for bad in [
            " ".repeat(MAX_OUTPUT_SCHEMA_BYTES + 1),
            r#"{"type":"object","oneOf":[]}"#.into(),
            r#"{"type":"string"}"#.into(),
            "{".into(),
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(OutputSchema::read(&path).is_err());
        }
    }
}
