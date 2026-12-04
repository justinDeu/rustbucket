//! A refusal a client tells apart by its code, not its text.

use rb_ipc::ErrorCode;

/// An error the daemon answers with `ServerEvent::Error { code }`. Return it
/// through `anyhow` like any other error: the daemon finds it anywhere in
/// the chain, and the message stays what a person reads.
#[derive(Debug)]
pub struct Refusal {
    pub code: ErrorCode,
    pub message: String,
}

impl Refusal {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The code of the first refusal in `error`'s chain.
    pub fn code_of(error: &anyhow::Error) -> Option<ErrorCode> {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<Self>())
            .map(|refusal| refusal.code)
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn the_code_is_found_under_context_and_the_message_is_unchanged() {
        let error = anyhow::Error::from(Refusal::new(ErrorCode::NotOwner, "read-only"));
        assert_eq!(Refusal::code_of(&error), Some(ErrorCode::NotOwner));
        assert_eq!(format!("{error:#}"), "read-only");
        let wrapped = Err::<(), _>(error).context("setting options").unwrap_err();
        assert_eq!(Refusal::code_of(&wrapped), Some(ErrorCode::NotOwner));
        assert_eq!(Refusal::code_of(&anyhow::anyhow!("plain")), None);
    }
}
