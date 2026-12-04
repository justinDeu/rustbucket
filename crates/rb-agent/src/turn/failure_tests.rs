//! How a failed turn is tagged for its clients.

use super::{failure_kind, is_retryable};
use rb_providers::error::{ProviderError, ProviderErrorKind};
use rb_schema::event::FailureKind;

fn provider(kind: ProviderErrorKind, message: &str) -> anyhow::Error {
    ProviderError::new(kind, message).into()
}

#[test]
fn a_provider_failure_is_tagged_by_what_went_wrong() {
    let cases = [
        (ProviderErrorKind::Auth, FailureKind::AuthError),
        (ProviderErrorKind::RateLimited, FailureKind::RateLimited),
        (ProviderErrorKind::Overloaded, FailureKind::ProviderError),
        (ProviderErrorKind::Server, FailureKind::ProviderError),
        (ProviderErrorKind::Connection, FailureKind::ProviderError),
        (ProviderErrorKind::IdleTimeout, FailureKind::ProviderError),
        (ProviderErrorKind::Fatal, FailureKind::ProviderError),
    ];
    for (kind, tag) in cases {
        assert_eq!(failure_kind(&provider(kind, "x")), tag, "{kind:?}");
    }
}

#[test]
fn a_prompt_that_does_not_fit_is_a_context_overflow() {
    let err = provider(
        ProviderErrorKind::Fatal,
        "This model's maximum context length is 8192 tokens",
    );
    assert_eq!(failure_kind(&err), FailureKind::ContextOverflow);
}

#[test]
fn a_failure_that_is_not_the_providers_is_internal() {
    assert_eq!(
        failure_kind(&anyhow::anyhow!("disk full")),
        FailureKind::Internal
    );
}

#[test]
fn only_a_failure_that_may_pass_is_retryable() {
    assert!(is_retryable(&provider(ProviderErrorKind::Overloaded, "x")));
    assert!(is_retryable(&provider(ProviderErrorKind::RateLimited, "x")));
    assert!(!is_retryable(&provider(ProviderErrorKind::Auth, "x")));
    assert!(!is_retryable(&provider(ProviderErrorKind::Fatal, "x")));
    assert!(!is_retryable(&anyhow::anyhow!("disk full")));
}
